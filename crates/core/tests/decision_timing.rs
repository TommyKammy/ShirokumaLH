//! 1回の権限判定の時間（段階0の計画02の受け入れ条件）。通常のテストでは実行しない。
//!
//! ```bash
//! cargo test -p shirokuma-core --release --test decision_timing -- --ignored --nocapture
//! cargo test -p shirokuma-core --release --target wasm32-wasip1 --test decision_timing -- --ignored --nocapture
//! ```
//!
//! 結果は docs/measurements/02-authz-decision.md に記録する。
mod common;

use common::*;
use shirokuma_core::catalog::{Detail, Principal};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;
use std::hint::black_box;
use std::time::Instant;

const ROLE_DEPTH: usize = 20;
const SCHEMAS: usize = 10;
const TABLES_PER_SCHEMA: usize = 100;
const ITERATIONS: u32 = 20_000;

fn per_call(label: &str, iterations: u32, mut f: impl FnMut()) {
    // 暖機
    for _ in 0..iterations / 10 {
        f();
    }
    let start = Instant::now();
    for _ in 0..iterations {
        f();
    }
    let ns = start.elapsed().as_nanos() as f64 / iterations as f64;
    println!("{label:<58} {:>10.2} µs", ns / 1000.0);
}

#[test]
#[ignore]
fn decision_timing() {
    let mut fx = Fx::new();
    // ロールの鎖: R0 ← R1 ← ... ← R19（R19が全部を継承する）。R0はSYSADMINの下。
    for i in 0..ROLE_DEPTH {
        fx.role_new(&format!("R{i}"));
        if i > 0 {
            fx.grant_role(&format!("R{}", i - 1), &format!("R{i}"));
        }
    }
    fx.grant_role(&format!("R{}", ROLE_DEPTH - 1), "SYSADMIN");
    let top = format!("R{}", ROLE_DEPTH - 1);
    fx.user_new("BENCH", &[&top]);
    let sysadmin = fx.admin("SYSADMIN");
    fx.database(&sysadmin, "DB");
    let mut target = None;
    for s in 0..SCHEMAS {
        fx.schema(&sysadmin, &format!("DB.S{s}"), false);
        fx.grant(
            &sysadmin,
            &[Privilege::Usage],
            ObjectKind::Schema,
            &format!("DB.S{s}"),
            "R0",
        )
        .unwrap();
        for t in 0..TABLES_PER_SCHEMA {
            let id = fx.ok(
                &sysadmin,
                ObjectKind::Table,
                &format!("DB.S{s}.T{t}"),
                Detail::Table {
                    keys: Vec::new(),
                    columns: cols(&["A", "B"]),
                },
            );
            // 各テーブルに、鎖のどこかのロールへ SELECT を付与する。
            let role = format!("R{}", t % ROLE_DEPTH);
            fx.grant(
                &sysadmin,
                &[Privilege::Select, Privilege::Insert],
                ObjectKind::Table,
                &format!("DB.S{s}.T{t}"),
                &role,
            )
            .unwrap();
            target = Some(id);
        }
    }
    fx.grant(
        &sysadmin,
        &[Privilege::Usage],
        ObjectKind::Database,
        "DB",
        "R0",
    )
    .unwrap();
    let target = target.unwrap();
    let grants = fx.cat.privilege_grants().count();
    let objects = fx.cat.objects().count();
    println!(
        "catalog: {objects} objects, {grants} privilege grants, role depth {ROLE_DEPTH}, iterations {ITERATIONS}"
    );

    // 鎖の最上位から、最下位（R0）に付いたUSAGEと、途中のロールに付いたSELECTを判定する。
    let p = fx.p("BENCH", &top);
    let deny = Principal {
        user: Some(fx.user("BENCH")),
        primary_role: fx.sys().public,
        secondary_roles: vec![],
    };
    fx.cat
        .check_privilege(&p, target, Privilege::Select)
        .unwrap();
    fx.cat
        .check_privilege(&deny, target, Privilege::Select)
        .unwrap_err();

    per_call(
        "check_privilege (role set rebuilt per call, allow)",
        ITERATIONS,
        || {
            black_box(
                fx.cat
                    .check_privilege(black_box(&p), target, Privilege::Select),
            )
            .unwrap();
        },
    );
    per_call(
        "check_privilege (role set rebuilt per call, deny)",
        ITERATIONS,
        || {
            black_box(
                fx.cat
                    .check_privilege(black_box(&deny), target, Privilege::Select),
            )
            .unwrap_err();
        },
    );
    let rs = fx.cat.role_set(&p).unwrap();
    per_call(
        "check_privilege_with (role set reused, allow)",
        ITERATIONS * 10,
        || {
            black_box(
                fx.cat
                    .check_privilege_with(black_box(&rs), target, Privilege::Select),
            )
            .unwrap();
        },
    );
    per_call("role_set (session to effective roles)", ITERATIONS, || {
        black_box(fx.cat.role_set(black_box(&p))).unwrap();
    });
    let ctx = shirokuma_core::catalog::NameContext::default();
    let target_name = name(&format!("DB.S{}.T{}", SCHEMAS - 1, TABLES_PER_SCHEMA - 1));
    per_call(
        "resolve + check (name to object, then SELECT)",
        ITERATIONS,
        || {
            let id = fx
                .cat
                .resolve(black_box(&p), ObjectKind::Table, ctx, &target_name)
                .unwrap();
            black_box(fx.cat.check_privilege(&p, id, Privilege::Select)).unwrap();
        },
    );
    // 変更は作業用の複製に対して行うので、カタログの大きさに比例する。
    let mut toggle = false;
    per_call(
        "grant/revoke (one mutation, whole-catalog copy)",
        200,
        || {
            toggle = !toggle;
            let r = if toggle {
                fx.grant(
                    &sysadmin,
                    &[Privilege::Delete],
                    ObjectKind::Table,
                    "DB.S0.T0",
                    "R0",
                )
            } else {
                fx.cat.revoke(
                    &sysadmin,
                    ctx,
                    &privs(&[Privilege::Delete]),
                    &on(ObjectKind::Table, "DB.S0.T0"),
                    &n("R0"),
                    false,
                    false,
                )
            };
            r.unwrap();
        },
    );
}
