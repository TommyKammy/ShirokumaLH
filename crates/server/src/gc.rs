//! Private maintenance process. Never mount these operations on the SQL router.
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};
use shirokuma_engine::{
    Engine, EngineConfig, EngineError,
    gc::{Collector, Inventory, Plan},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;

#[derive(Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
enum Request {
    Clone {
        step: Box<shirokuma_contracts::clone::CloneStep>,
    },
    Plan {
        inventory: Inventory,
    },
    Sweep {
        inventory: Inventory,
        plan: Plan,
    },
}

struct Worker {
    engine: Engine,
    config: EngineConfig,
    bucket: String,
}

impl Worker {
    async fn handle(&self, request: Request) -> Result<Value, EngineError> {
        let gc = Collector::new(&self.engine, &self.config, &self.bucket)?;
        match request {
            Request::Clone { step } => Ok(self.engine.clone_reply(*step).await),
            Request::Plan { inventory } => Ok(serde_json::to_value(gc.plan(inventory).await?)?),
            Request::Sweep { inventory, plan } => {
                Ok(serde_json::to_value(gc.collect(&plan, inventory).await?)?)
            }
        }
    }

    // Node owns the account journal. It acknowledges a tick only after the
    // checkpoint is durable. EOF on either side leaves recovery to the next run.
    async fn scheduled(&self) -> Result<(), Box<dyn std::error::Error>> {
        let seconds: u64 = std::env::var("SHIROKUMA_GC_INTERVAL_SECONDS")
            .unwrap_or_else(|_| "86400".into())
            .parse()?;
        if seconds == 0 {
            return Err("Invalid GC interval".into());
        }
        let mut interval = tokio::time::interval(Duration::from_secs(seconds));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            println!("tick");
            loop {
                let mut line = String::new();
                if std::io::stdin().read_line(&mut line)? == 0 {
                    return Ok(());
                }
                if line.trim() == "done" {
                    break;
                }
                let result = self.handle(serde_json::from_str(&line)?).await;
                match result {
                    Ok(value) => println!("{value}"),
                    Err(e) => println!("{}", json!({"error":e.code.as_str()})),
                }
            }
        }
    }
}

/// Native task timer: only emits ticks on its own tokio interval. The Node edge performs
/// scheduling and execution against the Account journal, independently of GC.
pub async fn task_worker() -> Result<(), Box<dyn std::error::Error>> {
    let seconds: u64 = std::env::var("SHIROKUMA_TASK_INTERVAL_SECONDS")
        .unwrap_or_else(|_| "60".into())
        .parse()?;
    if seconds == 0 {
        return Err("Invalid task interval".into());
    }
    let mut interval = tokio::time::interval(Duration::from_secs(seconds));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        println!("tick");
        loop {
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line.trim() == "done" {
                break;
            }
        }
    }
}

pub async fn run(http: bool) -> Result<(), Box<dyn std::error::Error>> {
    let config = EngineConfig::from_env()?;
    let worker = Worker {
        engine: Engine::connect(&config).await?,
        config,
        bucket: std::env::var("SHIROKUMA_GC_BUCKET")?,
    };
    if !http {
        return worker.scheduled().await;
    }
    let token = std::env::var("SHIROKUMA_GC_TOKEN")?;
    if token.len() < 32 {
        return Err("GC requires a dedicated service credential".into());
    }
    let auth = format!("Bearer {token}");
    let worker = Arc::new(Mutex::new(worker));
    let app = Router::new().route(
        "/gc",
        post(move |headers: HeaderMap, Json(request): Json<Request>| {
            let worker = worker.clone();
            let allowed = headers
                .get("authorization")
                .is_some_and(|v| v.as_bytes() == auth.as_bytes());
            async move {
                if !allowed {
                    return Err(StatusCode::FORBIDDEN);
                }
                worker
                    .lock()
                    .await
                    .handle(request)
                    .await
                    .map(Json)
                    .map_err(|_| StatusCode::CONFLICT)
            }
        }),
    );
    let listen = std::env::var("SHIROKUMA_GC_LISTEN").unwrap_or_else(|_| "127.0.0.1:18085".into());
    axum::serve(tokio::net::TcpListener::bind(listen).await?, app).await?;
    Ok(())
}
