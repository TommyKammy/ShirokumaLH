//! Resource Monitor の Account 台帳・再プレイ・停止/解除（仕様書 §9.13.3）。
use serde_json::{Value as Json, json};
use shirokuma_adapters_cloudflare::account::{Account, Entry, LOG_FORMAT, U128};

struct Primary {
    account: Account,
    log: Vec<Entry>,
    n: u128,
}

impl Primary {
    fn new() -> Primary {
        let mut p = Primary {
            account: Account::new(),
            log: Vec::new(),
            n: 1,
        };
        p.apply(Entry::Bootstrap {
            account: "ACME".into(),
            admin_user: "ADMIN".into(),
            issuer: "test".into(),
            seed: U128(0xabc << 64),
            now: 1,
            setup_credential: false,
            format: LOG_FORMAT,
            admin_subject: None,
        })
        .unwrap();
        p.apply(Entry::OpenSession {
            key: "admin".into(),
            user: "ADMIN".into(),
        })
        .unwrap();
        p
    }

    fn next(&mut self) -> U128 {
        self.n += 1;
        U128((self.n << 96) | self.n)
    }

    fn apply(&mut self, entry: Entry) -> Result<Json, String> {
        let a = self
            .account
            .apply(&entry)
            .map_err(|e| e.code.as_str().to_string())?;
        if a.changed {
            self.log.push(entry);
        }
        if let Some(err) = a.reply.get("error") {
            return Err(err["code"].as_str().unwrap().to_string());
        }
        Ok(a.reply)
    }

    fn sql_at(&mut self, sql: &str, now: i64) -> Result<Json, String> {
        let (operation, seed) = (self.next(), self.next());
        self.apply(Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: sql.into(),
            operation,
            seed,
            now,
            client_operation: false,
        })
    }

    fn sql(&mut self, sql: &str) -> Result<Json, String> {
        self.sql_at(sql, 1000)
    }

    fn all(&mut self, script: &str) {
        for s in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.sql(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        }
    }
}

fn replay(log: &[Entry]) -> Account {
    let mut a = Account::new();
    for e in log {
        let applied = a.apply(e).unwrap();
        assert!(
            applied.changed,
            "a logged entry must change the replica: {e:?}"
        );
    }
    a
}

fn rows(reply: &Json) -> Vec<Vec<Json>> {
    reply["rows"]["rows"]
        .as_array()
        .unwrap()
        .clone()
        .into_iter()
        .map(|r| r.as_array().unwrap().clone())
        .collect()
}

fn column(reply: &Json, name: &str) -> usize {
    reply["rows"]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .position(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("missing column {name}"))
}

#[test]
fn resource_monitor_usage_notify_suspend_and_replay() {
    let mut p = Primary::new();
    p.all(
        "USE ROLE ACCOUNTADMIN;
         CREATE WAREHOUSE wh;
         CREATE RESOURCE MONITOR daily WITH CREDIT_QUOTA = 10
           TRIGGERS ON 50 PERCENT DO NOTIFY
                    ON 100 PERCENT DO SUSPEND",
    );
    let wh = p.account.warehouse_ids(&["WH".into()]).unwrap().remove(0);
    p.sql("ALTER WAREHOUSE wh SET RESOURCE_MONITOR = daily")
        .unwrap();
    let id = U128(u128::from_str_radix(&wh, 16).unwrap());
    let instance = format!("{wh}@XSMALL@G");
    // Warehouse is ready and an instance starts at 1s.
    p.apply(Entry::WarehouseEvent {
        warehouse: id,
        event: "ready".into(),
        now: 1000,
        gate: Some(wh.clone()),
    })
    .unwrap();
    p.apply(Entry::InstanceStart {
        instance: instance.clone(),
        size: "XSMALL".into(),
        now: 1000,
        replaces: None,
    })
    .unwrap();
    // 5 seconds later: 5 units, 50% NOTIFY fires once.
    let notify = p.apply(Entry::ResourceTick { now: 6000 }).unwrap();
    assert!(notify.get("error").is_none());
    let cols = [
        "used_credits",
        "notify_fired",
        "suspend_fired",
        "notification_count",
    ];
    let reply = p
        .sql_at("SHOW RESOURCE MONITORS LIKE 'DAILY'", 6000)
        .unwrap();
    let at = |name: &str| column(&reply, name);
    let row = rows(&reply).remove(0);
    assert_eq!(row[at(cols[0])], json!(5));
    assert_eq!(row[at(cols[1])], json!(true));
    assert_eq!(row[at(cols[2])], json!(false));
    assert_eq!(row[at(cols[3])], json!(1));
    let before = p.log.len();
    let duplicate = p.apply(Entry::ResourceTick { now: 6000 }).unwrap();
    assert_eq!(duplicate["kind"], json!("done"));
    assert_eq!(p.log.len(), before, "same observation must not append");
    // 10 seconds: SUSPEND fires and the warehouse enters SUSPENDING.
    let suspend = p.apply(Entry::ResourceTick { now: 11000 }).unwrap();
    assert!(
        suspend["reconcile"]
            .as_array()
            .unwrap()
            .contains(&json!(wh))
    );
    let show = p.sql_at("SHOW WAREHOUSES LIKE 'WH'", 11000).unwrap();
    let state_at = column(&show, "state");
    let monitor_at = column(&show, "resource_monitor");
    let row = rows(&show).remove(0);
    assert_eq!(row[state_at], json!("SUSPENDING"));
    assert_eq!(row[monitor_at], json!("DAILY"));
    // A new instance start is refused while the monitor block is active.
    let denied = p
        .apply(Entry::InstanceStart {
            instance: instance.clone(),
            size: "XSMALL".into(),
            now: 12000,
            replaces: None,
        })
        .unwrap();
    assert_eq!(denied["granted"], json!(false));
    assert_eq!(denied["limit"], json!("resource_monitor"));
    assert_eq!(
        p.sql_at("ALTER WAREHOUSE wh RESUME", 12000),
        Err("RESOURCE_LIMIT_EXCEEDED".into())
    );
    // Replay reproduces usage, fired triggers and the block.
    let replica = replay(&p.log);
    assert_eq!(replica.version(), p.account.version());
    let replay_show = replica
        .bind_at(
            "admin",
            "SHOW RESOURCE MONITORS",
            U128(7),
            None,
            Some(11000),
        )
        .unwrap();
    let live_show = p
        .account
        .bind_at(
            "admin",
            "SHOW RESOURCE MONITORS",
            U128(7),
            None,
            Some(11000),
        )
        .unwrap();
    assert_eq!(replay_show, live_show);
    let notify_at = column(&replay_show, "notify_fired");
    let suspend_at = column(&replay_show, "suspend_fired");
    let row = rows(&replay_show).remove(0);
    assert_eq!(row[notify_at], json!(true));
    assert_eq!(row[suspend_at], json!(true));

    // Unassign clears the block. Drained moves the state to SUSPENDED; DROP is then allowed.
    let unset = p
        .sql_at("ALTER WAREHOUSE wh UNSET RESOURCE_MONITOR", 13000)
        .unwrap();
    assert!(unset.get("reconcile").is_some());
    p.apply(Entry::WarehouseEvent {
        warehouse: id,
        event: "drained".into(),
        now: 13000,
        gate: Some(wh),
    })
    .unwrap();
    p.sql_at("DROP RESOURCE MONITOR daily", 14000).unwrap();
    let show = p.sql_at("SHOW WAREHOUSES LIKE 'WH'", 14000).unwrap();
    let state_at = column(&show, "state");
    let monitor_at = column(&show, "resource_monitor");
    let row = rows(&show).remove(0);
    assert_eq!(row[state_at], json!("SUSPENDED"));
    assert_eq!(row[monitor_at], Json::Null);
}

#[test]
fn resource_monitor_day_rollover_resets_and_does_not_start_warehouses() {
    let mut p = Primary::new();
    p.all(
        "USE ROLE ACCOUNTADMIN;
         CREATE WAREHOUSE wh;
         CREATE RESOURCE MONITOR daily WITH CREDIT_QUOTA = 1
           TRIGGERS ON 100 PERCENT DO NOTIFY;
         ALTER WAREHOUSE wh SET RESOURCE_MONITOR = daily",
    );
    let wh = p.account.warehouse_ids(&["WH".into()]).unwrap().remove(0);
    let id = U128(u128::from_str_radix(&wh, 16).unwrap());
    let midnight = 20 * 86_400_000_i64; // UTC day boundary in ms
    p.apply(Entry::WarehouseEvent {
        warehouse: id,
        event: "ready".into(),
        now: midnight + 1000,
        gate: Some(wh.clone()),
    })
    .unwrap();
    p.apply(Entry::InstanceStart {
        instance: format!("{wh}@XSMALL@G"),
        size: "XSMALL".into(),
        now: midnight + 1000,
        replaces: None,
    })
    .unwrap();
    p.apply(Entry::ResourceTick {
        now: midnight + 2100,
    })
    .unwrap();
    let reply = p
        .sql_at("SHOW RESOURCE MONITORS LIKE 'DAILY'", midnight + 2100)
        .unwrap();
    let notify_at = column(&reply, "notify_fired");
    assert_eq!(rows(&reply).remove(0)[notify_at], json!(true));
    // Cross UTC midnight: fired resets, continuing run counts only the new day's part.
    let next = midnight + 86_400_000 + 500;
    p.apply(Entry::ResourceTick { now: next }).unwrap();
    let reply = p
        .sql_at("SHOW RESOURCE MONITORS LIKE 'DAILY'", next)
        .unwrap();
    let notify_at = column(&reply, "notify_fired");
    let used_at = column(&reply, "used_credits");
    let row = rows(&reply).remove(0);
    assert_eq!(row[notify_at], json!(false));
    assert_eq!(row[used_at], json!(0));
    let show = p.sql_at("SHOW WAREHOUSES LIKE 'WH'", next).unwrap();
    let state_at = column(&show, "state");
    assert_eq!(
        rows(&show).remove(0)[state_at],
        json!("STARTED"),
        "day rollover must not start or suspend the warehouse itself"
    );
}
