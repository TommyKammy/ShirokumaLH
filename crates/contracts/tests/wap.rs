//! WAP コマンドの振り分けと能力（仕様書 §9.13.4）。
use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::{Command, Name};

fn name() -> Name {
    Name(vec!["db".into(), "s".into(), "t".into()])
}

#[test]
fn wap_commands_have_control_route_and_required_capabilities() {
    let commands = [
        (
            Command::WapWrite {
                name: "BATCH1".into(),
                table: name(),
                sql: "INSERT INTO db.s.t VALUES (1)".into(),
            },
            Capabilities::WRITE,
        ),
        (Command::ShowWaps { table: name() }, Capabilities::READ),
        (
            Command::WapAudit {
                name: "BATCH1".into(),
                table: name(),
                expected_rows: 3,
            },
            Capabilities::READ.union(Capabilities::WRITE),
        ),
        (
            Command::WapPublish {
                name: "BATCH1".into(),
                table: name(),
            },
            Capabilities::WRITE,
        ),
        (
            Command::WapDiscard {
                name: "BATCH2".into(),
                table: name(),
            },
            Capabilities::WRITE,
        ),
    ];
    for (command, capabilities) in commands {
        assert_eq!(command.route(), Route::Control);
        assert_eq!(command.capabilities(), capabilities);
        let json = serde_json::to_string(&command).unwrap();
        assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), command);
    }
}
