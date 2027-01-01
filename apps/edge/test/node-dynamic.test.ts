import { tableFromArrays, tableToIPC } from "apache-arrow";
import { DatabaseSync } from "node:sqlite";
import { expect, it } from "vitest";
import { dynamicPlan, executeDynamic } from "../src/node/dynamic";

const ddl =
  "CREATE DYNAMIC TABLE D.S.DT TARGET_LAG='60 SECONDS' WAREHOUSE=W AS SELECT K,COUNT(*) AS LINES,SUM(V) AS NET FROM D.S.SRC GROUP BY K";

it("limits Native refresh to a single grouped definition", () => {
  expect(dynamicPlan(ddl)?.[2]).toContain("SCHEDULE = '1 MINUTES'");
  for (const sql of [
    ddl + "; DROP TABLE D.S.SRC",
    ddl.replace("60", "59"),
    ddl.replace("BY K", "BY V"),
    ddl.replace("SUM", "MEDIAN"),
  ])
    expect(() => dynamicPlan(sql)).toThrow();
  expect(dynamicPlan("SELECT 1")).toBeUndefined();
});

it("does not operate a replacement Task or drop pre-existing objects", async () => {
  const db = new DatabaseSync(":memory:");
  const calls: string[] = [];
  let taskId = "first";
  let rejectTable = true;
  const run = async (sql: string) => {
    calls.push(sql);
    if (rejectTable && sql.startsWith("CREATE TABLE"))
      throw new Error("already exists");
    return Response.json({
      rows: [["LH_DT_DT", "D", "S", ...Array(9).fill(null), taskId]],
    });
  };
  const execute = (sql: string) =>
    executeDynamic(db, dynamicPlan(sql)!, run, run);
  try {
    await expect(execute(ddl)).rejects.toThrow("already exists");
    expect(calls.filter((x) => x.startsWith("DROP"))).toEqual([
      "DROP STREAM IF EXISTS D.S.DT_LH_CHANGES",
    ]);
    rejectTable = false;
    await execute(ddl);
    await execute("ALTER DYNAMIC TABLE D.S.DT REFRESH");
    const derived = ddl
      .replace("D.S.DT", "D.S.CHILD")
      .replace("D.S.SRC", "D.S.DT")
      .replace("SUM(V)", "SUM(NET)");
    await expect(execute(derived.replace("60", "120"))).rejects.toThrow(
      "TARGET_LAG",
    );
    taskId = "replacement";
    await expect(execute(derived)).rejects.toThrow("replaced");
    await expect(
      execute("ALTER DYNAMIC TABLE D.S.DT REFRESH"),
    ).rejects.toThrow();
    expect(calls.filter((x) => x.startsWith("EXECUTE"))).toHaveLength(1);
    expect(await (await execute("SHOW DYNAMIC TABLES")).json()).toEqual({
      rows: [],
    });
  } finally {
    db.close();
  }
});

const pair =
  "CREATE DYNAMIC TABLE D.S.J TARGET_LAG='1 MINUTE' WAREHOUSE=W AS SELECT a.k, COUNT(*) AS lines, SUM(a.net-b.net) AS net FROM D.S.X a JOIN D.S.Y b ON a.k=b.k GROUP BY a.k";

it("tracks both parents, rejects indirect cycles before DDL and unwinds both streams", async () => {
  const db = new DatabaseSync(":memory:");
  const calls: string[] = [];
  const run = async (sql: string) => {
    calls.push(sql);
    if (sql.startsWith("SELECT (SYSTEM$"))
      return new Response(
        Uint8Array.from(tableToIPC(tableFromArrays({ pending: [false] }))),
      );
    return Response.json({
      rows: ["X", "Y", "J"].map((k) => [
        "LH_DT_" + k,
        "D",
        "S",
        ...Array(9).fill(null),
        k,
      ]),
    });
  };
  const execute = (sql: string) =>
    executeDynamic(db, dynamicPlan(sql)!, run, run);
  try {
    expect(() => dynamicPlan(pair.replace("b.k", "b.other"))).toThrow();
    expect(() => dynamicPlan(pair.replace("D.S.Y", "D.S.J"))).toThrow();
    await execute(ddl.replace("D.S.DT", "D.S.X"));
    await execute(
      ddl.replace("D.S.DT", "D.S.Y").replace("D.S.SRC", "D.S.OTHER"),
    );
    await execute(pair);
    expect(
      calls.some((s) =>
        s.includes("J_LH_LEFT UNION SELECT K FROM D.S.J_LH_RIGHT"),
      ),
    ).toBe(true);
    const count = calls.length;
    await expect(
      execute(ddl.replace("D.S.DT", "D.S.OTHER").replace("D.S.SRC", "D.S.J")),
    ).rejects.toThrow("cycle");
    expect(calls.length).toBe(count);
    const failed = async (sql: string) =>
      sql.startsWith("CREATE TABLE")
        ? new Response(null, { status: 409 })
        : run(sql);
    expect(
      (
        await executeDynamic(
          db,
          dynamicPlan(pair.replace("D.S.J", "D.S.BAD"))!,
          run,
          failed,
        )
      ).status,
    ).toBe(409);
    expect(calls.slice(-2)).toEqual([
      "DROP STREAM IF EXISTS D.S.BAD_LH_RIGHT",
      "DROP STREAM IF EXISTS D.S.BAD_LH_LEFT",
    ]);
  } finally {
    db.close();
  }
});

it("uses the same extrema for initial publication and affected-key refresh", () => {
  for (const fn of ["MIN", "MAX"]) {
    const plan = dynamicPlan(ddl.replace("SUM", fn))!;
    for (const statement of plan.slice(1, 3)) {
      expect(statement).toContain(`${fn}(V) AS NET`);
    }
  }
});

it("preserves quoted columns, including escaped quotes, and shares lineage with refresh", () => {
  const query = ddl.replace(
    "COUNT(*) AS LINES,SUM(V) AS NET",
    'COUNT(*) AS "Row Count",SUM("Gross  Price") AS "Total", MIN(V) AS "low", MAX(V) AS "a""b"',
  );
  const plan = dynamicPlan(query)!;
  for (const stmt of plan.slice(1, 3)) {
    expect(stmt).toContain('SUM("Gross  Price") AS "Total"');
    expect(stmt).toContain('MAX(V) AS "a""b"');
  }
  expect(plan[2]).toContain('s."Row Count" IS NULL');
  expect(plan[2]).toContain('"a""b"=s."a""b"');
  expect(JSON.parse(plan.model!.lineage)).toEqual({
    K: ["D.S.SRC.K"],
    "Row Count": ["D.S.SRC.*", "D.S.SRC.K"],
    Total: ['D.S.SRC."Gross  Price"', "D.S.SRC.K"],
    low: ["D.S.SRC.V", "D.S.SRC.K"],
    'a"b': ["D.S.SRC.V", "D.S.SRC.K"],
  });
  for (const alias of ['"LINES"', "K", "LH_PARENT_PENDING", '"unclosed'])
    expect(() => dynamicPlan(ddl.replace("AS NET", "AS " + alias))).toThrow();
});

it("keeps the pending guard independent of aliases", () => {
  const q = pair
    .replace("AS lines", "AS records")
    .replace("AS net", 'AS "Net", MAX(A.HIGH+B.LOW) AS peak');
  const model = dynamicPlan(q)!.model!;
  expect(model.statement("pending")).toContain(
    'o."Net",o.PEAK, (pending) AS LH_PARENT_PENDING',
  );
  expect(JSON.parse(model.lineage).PEAK).toEqual([
    "D.S.X.HIGH",
    "D.S.Y.LOW",
    "D.S.X.K",
    "D.S.Y.K",
  ]);
});

it("keeps special alias names, canonicalizes key references and accepts a day in seconds", () => {
  const p = dynamicPlan(
    ddl
      .replace("60 SECONDS", "86400 SECONDS")
      .replace("SELECT K", 'SELECT "K"')
      .replace("V) AS NET", 'K) AS "__proto__"'),
  )!;
  expect(p.model!.minutes).toBe(1440);
  expect(JSON.parse(p.model!.lineage)["__proto__"]).toEqual(["D.S.SRC.K"]);
  expect(() =>
    dynamicPlan(ddl.replace("60 SECONDS", "86460 SECONDS")),
  ).toThrow();
  expect(() => dynamicPlan(pair.replace("b.k", 'b."K"'))).not.toThrow();
});

it("unregisters failed RESUME on HTTP errors and exceptions", async () => {
  for (const throws of [false, true]) {
    const db = new DatabaseSync(":memory:");
    const child = async () =>
      Response.json({
        rows: [["LH_DT_DT", "D", "S", ...Array(9).fill(null), "id1"]],
      });
    const run = async () => {
      if (throws) throw new Error("resume failed");
      return new Response(null, { status: 409 });
    };
    try {
      const attempt = executeDynamic(db, dynamicPlan(ddl)!, run, child);
      if (throws) await expect(attempt).rejects.toThrow("resume failed");
      else expect((await attempt).status).toBe(409);
      expect(db.prepare("SELECT * FROM dynamic_tasks").all()).toEqual([]);
      expect(db.prepare("SELECT * FROM dynamic_inputs").all()).toEqual([]);
    } finally {
      db.close();
    }
  }
});

it("uses ordered composite keys and preserves right-side NULLs in left joins", () => {
  const sql = pair
    .replace("a.k,", "a.k,a.j,")
    .replace(
      " SUM(a.net-b.net)",
      " AVG(b.net) AS discount, COUNT(DISTINCT a.net)",
    )
    .replace(" JOIN ", " LEFT JOIN ")
    .replace("b.k GROUP BY a.k", "b.k AND a.j=b.j GROUP BY a.k,a.j");
  const plan = dynamicPlan(sql)!;
  expect(plan[2]).toContain("LEFT JOIN D.S.Y B ON A.K=B.K AND A.J=B.J");
  expect(plan[3]).toContain("t.J IS NULL AND s.J IS NULL");
  expect(plan[3]).toContain("COUNT(DISTINCT A.NET)");
  expect(JSON.parse(plan.model!.lineage).DISCOUNT[0]).toBe("D.S.Y.NET");
  for (const bad of [
    sql.replace("a.j=b.j", "a.j=b.k"),
    sql.replace("a.j,", "a.k,"),
    sql.replace("DISTINCT ", ""),
    sql.replace("a.k,a.j,", "a.j,a.k,"),
  ])
    expect(() => dynamicPlan(bad)).toThrow();
});
it("makes full reconciliation opt-in and changes state only through registered tasks", () => {
  const plan = dynamicPlan(ddl.replace("W AS", "W REFRESH_MODE=AUTO AS"))!;
  expect(plan.model!.auto).toBe(true);
  expect(plan[2]).toContain("COUNT(*)*2");
  expect(plan[2]).toContain("FROM D.S.SRC WHERE EXISTS");
  for (const action of ["SUSPEND", "RESUME"])
    expect(dynamicPlan("ALTER DYNAMIC TABLE D.S.DT " + action)).toEqual([
      "ALTER TASK D.S.LH_DT_DT " + action,
    ]);
});

it("migrates prior policy records and binds suspend/resume to the task identity", async () => {
  const db = new DatabaseSync(":memory:");
  db.exec(
    "CREATE TABLE dynamic_inputs(task_id TEXT PRIMARY KEY,source TEXT NOT NULL,lineage TEXT NOT NULL,minutes INTEGER NOT NULL); INSERT INTO dynamic_inputs VALUES('old','D.S.T','{}',1)",
  );
  let id = "created";
  const calls: string[] = [];
  const responder = async (sql: string) => {
    calls.push(sql);
    return Response.json({
      columns: [{ name: "NAME", type: "VARCHAR" }],
      rows: [["LH_DT_DT", "D", "S", ...Array(9).fill(null), id]],
    });
  };
  const execute = (sql: string) =>
    executeDynamic(db, dynamicPlan(sql)!, responder, responder);
  const change = (action: string) =>
    execute("ALTER DYNAMIC TABLE D.S.DT " + action);
  try {
    await expect(change("RESUME")).rejects.toThrow("not found");
    expect(
      db
        .prepare("SELECT adaptive FROM dynamic_inputs WHERE task_id='old'")
        .get()?.adaptive,
    ).toBe(0);
    await execute(ddl.replace("W AS", "W REFRESH_MODE=AUTO AS"));
    const result = (await (await execute("SHOW DYNAMIC TABLES")).json()) as {
      rows: string[][];
    };
    expect(result.rows[0]?.slice(-4, -2)).toEqual([
      "AUTO",
      "HALF_TARGET_WITH_32_KEY_BUDGET",
    ]);
    db.prepare("UPDATE dynamic_inputs SET adaptive=1 WHERE task_id=?").run(id);
    const legacy = (await (await execute("SHOW DYNAMIC TABLES")).json()) as {
      rows: string[][];
    };
    expect(legacy.rows[0]?.slice(-4, -2)).toEqual([
      "AUTO",
      "FULL_IF_NONEMPTY_KEYS_AT_LEAST_HALF_TARGET",
    ]);
    await change("SUSPEND");
    await change("RESUME");
    id = "other";
    for (const op of ["SUSPEND", "RESUME"])
      await expect(change(op)).rejects.toThrow("not found");
    expect(calls.filter((s) => s.startsWith("ALTER TASK"))).toHaveLength(3);
  } finally {
    db.close();
  }
});
it("supports four grouped keys but rejects a fifth", () => {
  for (const keys of ["A,B,C,D", "A,B,C,D,E"]) {
    const plan = () =>
      dynamicPlan(
        ddl.replace("SELECT K", "SELECT " + keys).replace("BY K", "BY " + keys),
      );
    if (keys.endsWith("E")) expect(plan).toThrow();
    else expect(plan()?.[2]).toContain("t.D IS NULL AND s.D IS NULL");
  }
});

it("checks a single parent before CTAS and schedules child catch-up independently", async () => {
  const db = new DatabaseSync(":memory:");
  let pending = true;
  const calls: string[] = [];
  const run = async (sql: string) => {
    calls.push(sql);
    if (sql.startsWith("SELECT (SYSTEM$"))
      return new Response(
        Uint8Array.from(tableToIPC(tableFromArrays({ pending: [pending] }))),
      );
    return Response.json({
      rows: ["DT", "CHILD"].map((n) => [
        "LH_DT_" + n,
        "D",
        "S",
        ...Array(9).fill(null),
        n,
      ]),
    });
  };
  const child = ddl
    .replace("D.S.DT", "D.S.CHILD")
    .replace("D.S.SRC", "D.S.DT")
    .replace("SUM(V)", "SUM(NET)");
  const execute = (sql: string) =>
    executeDynamic(db, dynamicPlan(sql)!, run, run);
  try {
    await execute(ddl);
    await expect(execute(child)).rejects.toMatchObject({
      code: "COMMIT_CONFLICT",
    });
    expect(calls.some((sql) => sql.startsWith("CREATE TABLE D.S.CHILD"))).toBe(
      false,
    );
    pending = false;
    await execute(child);
    const task = calls.find((sql) =>
      sql.startsWith("CREATE TASK D.S.LH_DT_CHILD"),
    );
    expect(task).toContain(
      "SCHEDULE = '1 MINUTES' WHEN SYSTEM$STREAM_HAS_DATA('D.S.CHILD_LH_CHANGES')",
    );
    expect(task).toContain(
      "(SYSTEM$STREAM_HAS_DATA('D.S.DT_LH_CHANGES')) AS LH_PARENT_PENDING",
    );
  } finally {
    db.close();
  }
});
