// エッジのHTTP入口（Hono）。WorkersとNodeの両方で動かす（ADR-0001 §4）。
// 段階0の計画01では、疎通の確認用の入口だけを置く。
import { Hono } from "hono";

export const app = new Hono();

app.get("/healthz", (c) => c.json({ status: "ok", service: "shirokumalh-edge" }));
