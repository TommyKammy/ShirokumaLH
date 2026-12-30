import { DatabaseSync } from "node:sqlite";
import { expect, it } from "vitest";
import { dynamicPlan, executeDynamic } from "../src/node/dynamic";

const ddl = "CREATE DYNAMIC TABLE D.S.DT TARGET_LAG='60 SECONDS' WAREHOUSE=W AS SELECT K,COUNT(*) AS LINES,SUM(V) AS NET FROM D.S.SRC GROUP BY K";

it("limits Native refresh to a single grouped definition", () => {
  expect(dynamicPlan(ddl)?.[2]).toContain("SCHEDULE = '1 MINUTES'");
  for (const sql of [ddl + "; DROP TABLE D.S.SRC", ddl.replace("60", "59"), ddl.replace("BY K","BY V"), ddl.replace("SUM","AVG")])
    expect(() => dynamicPlan(sql)).toThrow();
  expect(dynamicPlan("SELECT 1")).toBeUndefined();
});

it("does not operate a replacement Task or drop pre-existing objects", async () => {
  const db = new DatabaseSync(":memory:");
  const calls: string[] = [];
  let taskId = "first";
  let rejectTable = true;
  const run = async (sql:string) => {
    calls.push(sql);
    if (rejectTable && sql.startsWith("CREATE TABLE")) throw new Error("already exists");
    return Response.json({rows:[["LH_DT_DT","D","S",...Array(9).fill(null),taskId]]});
  };
  const execute = (sql:string) => executeDynamic(db,dynamicPlan(sql)!,run,run);
  try {
    await expect(execute(ddl)).rejects.toThrow("already exists");
    expect(calls.filter(x => x.startsWith("DROP"))).toEqual(["DROP STREAM IF EXISTS D.S.DT_LH_CHANGES"]);
    rejectTable = false;
    await execute(ddl);
    await execute("ALTER DYNAMIC TABLE D.S.DT REFRESH");
    const derived = ddl.replace("D.S.DT","D.S.CHILD").replace("D.S.SRC","D.S.DT").replace("SUM(V)","SUM(NET)");
    await expect(execute(derived.replace("60","120"))).rejects.toThrow("TARGET_LAG");
    taskId = "replacement";
    await expect(execute(derived)).rejects.toThrow("replaced");
    await expect(execute("ALTER DYNAMIC TABLE D.S.DT REFRESH")).rejects.toThrow();
    expect(calls.filter(x => x.startsWith("EXECUTE"))).toHaveLength(1);
    expect(await (await execute("SHOW DYNAMIC TABLES")).json()).toEqual({rows:[]});
  } finally {
    db.close();
  }
});
