// Synthetic fixtures for the Stage 3B-06 observation verifier.
// Everything in this file is synthetic. It never represents a production measurement.

const MINUTE = 60_000;
const START = Date.parse("2026-12-26T00:00:00.000Z");
const LOCAL_BASE = "http://127.0.0.1:8799";
const MEASURED_BASE = "https://observe.example.invalid";

const clone = (value) => structuredClone(value);
const iso = (ms) => new Date(ms).toISOString();
const hex = (value, width) => Math.abs(Number(value)).toString(16).padStart(width, "0").slice(-width);
const runId = (prefix, index) => {
  const n = Number(index) + 1;
  const body = `${hex(prefix.length, 8)}-${hex(n, 4)}-7000-8000-${hex(n * 2654435761, 12)}`;
  return `019b${hex(n, 4)}-${body.slice(9)}`;
};

function usage(vcpu, memory, disk) {
  return {
    vcpuSeconds: vcpu,
    memoryGiBSeconds: memory,
    diskGBSeconds: disk,
  };
}

function probe({ at, load, p95, pairs = 1000, base }) {
  const p99 = Number((p95 + 5.2).toFixed(2));
  const p50 = Number(Math.max(0, p95 - 4.1).toFixed(2));
  const server = {
    added_ms: { p50, p95, p99 },
    with_ms: { p50: p95 + 2.1, p95: p95 + 6.2, p99: p99 + 6 },
    without_ms: { p50: 1.2, p95: 2.4, p99: 3.1 },
  };
  return {
    base,
    label: load === 0 ? "morning-alone" : "morning-load",
    at: iso(at),
    load,
    load_stats: { requests: load === 0 ? 0 : load * 400, errors: 0 },
    network_retries: 0,
    placement: {
      request_colo: "NRT",
      edge: { colo: "NRT" },
      account: { colo: "KIX" },
      gate: { colo: "NRT" },
    },
    cold_ms: {
      placement_first: 1.1,
      placement_second: 1.0,
      gate_first_probe: 3.4,
      gate_second_probe: 2.2,
    },
    results: [
      {
        path: 2,
        sql: "SELECT 1",
        pairs,
        seconds: 12,
        server,
        added_ms: {
          p50: p50 + 2,
          p95: p95 + 7,
          p99: p99 + 8,
        },
        with_ms: { p50: p95 + 4, p95: p95 + 10, p99: p99 + 10 },
        without_ms: { p50: 4, p95: 5, p99: 6 },
      },
    ],
  };
}

export function makeSyntheticBundle(options = {}) {
  const provenance = options.provenance ?? "synthetic";
  const minutes = options.minutes ?? (provenance === "measured" ? 1440 : 10);
  const start = START;
  const end = start + minutes * MINUTE;
  const base = provenance === "measured" ? MEASURED_BASE : LOCAL_BASE;

  const workflowRuns = [];
  const history = [];
  const childHistory = [];
  const expectedSlots = [];
  const slots = [];
  for (let i = 0; i < minutes; i++) slots.push(start + i * MINUTE);
  const dataSlots = new Set([
    Math.min(2, minutes - 1),
    Math.min(Math.max(2, minutes - 3), minutes - 1),
  ]);
  const outputs = [];
  const parentSuccess = [];
  for (let i = 0; i < minutes; i++) {
    const at = slots[i];
    const attempts = i === Math.min(3, minutes - 1) ? 2 : 1;
    workflowRuns.push({
      id: `wf-${i + 1}`,
      class: "TaskWorkflow",
      name: "shirokumalh-task",
      slot: iso(at),
      created_at: iso(at),
      started_at: iso(at + 5_000),
      ended_at: iso(at + 8_000),
      state: "SUCCEEDED",
      attempts,
      retries: attempts - 1,
      steps: [{ name: "task-tick", attempts, state: "SUCCEEDED" }],
      error: null,
    });
    const id = runId("parent", i);
    const state = dataSlots.has(i) ? "SUCCEEDED" : "SKIPPED";
    history.push({
      name: "LOAD_T",
      database: "DB",
      schema: "S",
      run_id: id,
      scheduled_at: iso(at),
      started_at: state === "SUCCEEDED" ? iso(at + 5_000) : null,
      ended_at: state === "SUCCEEDED" ? iso(at + 8_000) : null,
      state,
      error_code: null,
      trigger: "SCHEDULED",
    });
    expectedSlots.push(iso(at));
    if (state === "SUCCEEDED") {
      parentSuccess.push({ id, index: i });
    }
  }
  let keyCounter = 2;
  for (const parent of parentSuccess) {
    const childId = runId("child", parent.index);
    childHistory.push({
      name: "CHILD_T",
      database: "DB",
      schema: "S",
      run_id: childId,
      scheduled_at: iso(slots[parent.index] + 8_000),
      started_at: iso(slots[parent.index] + 8_000),
      ended_at: iso(slots[parent.index] + 9_000),
      state: "SUCCEEDED",
      error_code: null,
      parent_run: parent.id,
      trigger: "CHILD",
    });
    outputs.push({
      key: String(keyCounter++),
      count: 1,
      run_id: parent.id,
      file_key: "landing/events/batch-1.json",
    });
  }
  const expectedOutputs = parentSuccess.map((_, index) => ({
    key: String(index + 2),
    count: 1,
  }));
  const successfulRunByIndex = new Map(parentSuccess.map((p) => [p.index, p.id]));
  for (const item of outputs) {
    const match = [...successfulRunByIndex.entries()].find(([, id]) => id === item.run_id);
    if (match) {
      item.file_key = match[0] < 5 ? "landing/events/batch-1.json" : "landing/events/batch-2.json";
    }
  }
  const skippedRuns = minutes - parentSuccess.length;

  const stopAt = start + 4 * MINUTE + 10_000;
  const resumeAt = start + 4 * MINUTE + 50_000;
  const batch1 = "landing/events/batch-1.json";
  const batch2 = "landing/events/batch-2.json";

  const measured = provenance === "measured";
  return {
    schema: "stage3b-observe/v1",
    provenance,
    label: measured ? "measured-fixture-3b-06" : "local-rehearsal-3b-06",
    captured_at: iso(end + MINUTE),
    window: {
      start: iso(start),
      end: iso(end),
    },
    environment: measured
      ? {
          kind: "cloudflare-isolated",
          platform: "cloudflare",
          account_class: "workers-paid-isolated",
          isolated: true,
          warm_pool: 0,
          colo: "NRT",
        }
      : {
          kind: "local-rehearsal",
          platform: "local",
          account_class: "synthetic",
          isolated: false,
          warm_pool: 0,
          colo: "local-synthetic",
        },
    notes: measured
      ? "Synthetic fixture that models the shape of a measured capture. It is NOT an actual measurement."
      : "Synthetic local rehearsal only. Not production evidence.",
    automation: {
      cron: [
        {
          name: "task-minute",
          expression: "* * * * *",
          workflow_class: "TaskWorkflow",
        },
      ],
      workflows: workflowRuns,
      tasks: {
        definitions: [
          {
            name: "LOAD_T",
            database: "DB",
            schema: "S",
            schedule_minutes: 1,
            parent: null,
            when_stream: "DB.S.CH",
            active_windows: [
              { start: iso(start - MINUTE), end: iso(end) },
            ],
          },
          {
            name: "CHILD_T",
            database: "DB",
            schema: "S",
            schedule_minutes: null,
            parent: "LOAD_T",
            when_stream: null,
            active_windows: [
              { start: iso(start), end: iso(end) },
            ],
          },
        ],
        history: [...history, ...childHistory],
        outputs: [],
        expected_outputs: [],
        streams: [
          {
            name: "DB.S.CH",
            task: "DB.S.LOAD_T",
            source: "DB.S.SRC",
            expected_outputs: expectedOutputs,
            outputs,
            remaining_diff_rows: 0,
            empty_cycles: skippedRuns,
            skipped_runs: skippedRuns,
            skipped_warehouse_starts: 0,
            skipped_engine_queries: 0,
          },
        ],
        explanations: [],
      },
      retries: [
        {
          kind: "task",
          id: "DB.S.LOAD_T",
          attempts: 2,
          final_state: "SUCCEEDED",
          effects: 1,
          double_apply: 0,
        },
      ],
      stop_recovery: [
        {
          kind: "task",
          name: "DB.S.LOAD_T",
          stopped_at: iso(stopAt),
          resumed_at: iso(resumeAt),
          runs_during_stop: 0,
          missing_after_resume: 0,
          duplicates_after_resume: 0,
          double_apply: 0,
          recovered: true,
        },
      ],
      explanations: [],
    },
    ingestion: {
      deliveries: [
        {
          id: "delivery-1",
          event_ids: ["e1", "e2"],
          rows: 2,
          r2_key: batch1,
          state: "DELIVERED",
          attempts: 1,
          delivered_at: iso(start + 2 * MINUTE),
        },
        {
          id: "delivery-2",
          event_ids: ["e3"],
          rows: 1,
          r2_key: batch2,
          state: "DELIVERED",
          attempts: 2,
          delivered_at: iso(start + 6 * MINUTE),
        },
      ],
      r2_objects: [
        {
          key: batch1,
          etag: "etag-batch-1",
          size: 128,
          rows: 2,
          event_ids: ["e1", "e2"],
        },
        {
          key: batch2,
          etag: "etag-batch-2",
          size: 64,
          rows: 1,
          event_ids: ["e3"],
        },
      ],
      pipe_runs: [
        {
          pipe: "LOAD_EVENTS",
          run_id: "pr-1",
          scheduled_at: iso(start + 3 * MINUTE),
          state: "SUCCEEDED",
          error_code: null,
          rows: 2,
          files: [{ key: batch1, etag: "etag-batch-1", size: 128 }],
        },
        {
          pipe: "LOAD_EVENTS",
          run_id: "pr-2",
          scheduled_at: iso(start + 6 * MINUTE),
          state: "FAILED",
          error_code: "INTERNAL_ERROR",
          rows: 0,
          files: [{ key: batch2, etag: "etag-batch-2", size: 64 }],
        },
        {
          pipe: "LOAD_EVENTS",
          run_id: "pr-3",
          scheduled_at: iso(start + 7 * MINUTE),
          state: "SUCCEEDED",
          error_code: null,
          rows: 1,
          files: [{ key: batch2, etag: "etag-batch-2", size: 64 }],
        },
      ],
      load_history: [
        {
          TABLE_NAME: "EVENTS",
          FILE_NAME: batch1,
          STATUS: "LOADED",
          ROW_COUNT: 2,
          ROW_PARSED: 2,
          ERROR_COUNT: 0,
          QUERY_ID: "q-load-1",
        },
        {
          TABLE_NAME: "EVENTS",
          FILE_NAME: batch2,
          STATUS: "LOAD_FAILED",
          ROW_COUNT: 0,
          ROW_PARSED: 0,
          ERROR_COUNT: 1,
          QUERY_ID: "q-load-2a",
        },
        {
          TABLE_NAME: "EVENTS",
          FILE_NAME: batch2,
          STATUS: "LOADED",
          ROW_COUNT: 1,
          ROW_PARSED: 1,
          ERROR_COUNT: 0,
          QUERY_ID: "q-load-2b",
        },
      ],
      outputs: [
        { key: "e1", count: 1, file_key: batch1 },
        { key: "e2", count: 1, file_key: batch1 },
        { key: "e3", count: 1, file_key: batch2 },
      ],
      expected_outputs: [
        { key: "e1", count: 1 },
        { key: "e2", count: 1 },
        { key: "e3", count: 1 },
      ],
      empty_idle: {
        pipe: "LOAD_EVENTS",
        cycles: 1500,
        engine_starts: 0,
        inspects: 0,
        prepares: 0,
        sends: 0,
        pipe_runs: 0,
        ledger_delta: 0,
        audit_events: 0,
      },
      scenarios: {
        coalesced_arrival: {
          observed: true,
          r2_key: batch1,
          event_ids: ["e1", "e2"],
          rows: 2,
        },
        partial_failure: {
          observed: true,
          failed_file: batch2,
          failed_status: "LOAD_FAILED",
          retry_status: "LOADED",
          successful_rows: 2,
          failed_rows: 1,
          retried_failed_file_success_count: 1,
          double_loaded_successful: 0,
        },
        retry: {
          observed: true,
          attempts: 2,
          final_state: "SUCCEEDED",
          double_apply: 0,
        },
        stop_recovery: {
          observed: true,
          stopped_at: iso(stopAt),
          resumed_at: iso(resumeAt),
          runs_during_stop: 0,
          missing_after_resume: 0,
          duplicates_after_resume: 0,
          double_apply: 0,
          recovered: true,
        },
      },
      explanations: [],
    },
    cost: {
      limits: [
        {
          phase: "start",
          at: iso(start),
          rows: {
            running_instances: { limit: 1, used: 0, unit: "instances" },
            daily_run_time: { limit: 900, used: 0, unit: "seconds" },
            storage: { limit: 1073741824, used: 0, unit: "bytes" },
            quarantined_storage: { limit: null, used: 0, unit: "bytes" },
            oldest_unsettled_operation: { limit: null, used: null, unit: "seconds" },
            warm_pool: { limit: 0, used: 0, unit: "instances" },
          },
        },
        {
          phase: "end",
          at: iso(end),
          rows: {
            running_instances: { limit: 1, used: 0, unit: "instances" },
            daily_run_time: { limit: 900, used: 120, unit: "seconds" },
            storage: { limit: 1073741824, used: 2048, unit: "bytes" },
            quarantined_storage: { limit: null, used: 0, unit: "bytes" },
            oldest_unsettled_operation: { limit: null, used: null, unit: "seconds" },
            warm_pool: { limit: 0, used: 0, unit: "instances" },
          },
        },
      ],
      budget: [
        {
          phase: "start",
          at: iso(start),
          ...{
            month: "2026-12",
            halted: false,
            config: {
              allowLargeInstance: false,
              halted: false,
              maxConcurrent: 1,
              maxRunSeconds: 900,
              lifetimeMarginSeconds: 300,
              freeFraction: 0.8,
              overageUsd: 2,
            },
            active: [],
            usedSoFar: usage(0, 0, 0),
            committed: usage(0, 0, 0),
            costBeyondAllowanceUsd: 0,
            committedCostBeyondAllowanceUsd: 0,
          },
        },
        {
          phase: "after_stop",
          at: iso(start + 8 * MINUTE),
          ...{
            month: "2026-12",
            halted: true,
            config: {
              allowLargeInstance: false,
              halted: false,
              maxConcurrent: 1,
              maxRunSeconds: 900,
              lifetimeMarginSeconds: 300,
              freeFraction: 0.8,
              overageUsd: 2,
            },
            active: [],
            usedSoFar: usage(1.2, 8.4, 3.6),
            committed: usage(1.2, 8.4, 3.6),
            costBeyondAllowanceUsd: 0,
            committedCostBeyondAllowanceUsd: 0,
          },
        },
        {
          phase: "end",
          at: iso(end),
          ...{
            month: "2026-12",
            halted: false,
            config: {
              allowLargeInstance: false,
              halted: false,
              maxConcurrent: 1,
              maxRunSeconds: 900,
              lifetimeMarginSeconds: 300,
              freeFraction: 0.8,
              overageUsd: 2,
            },
            active: [],
            usedSoFar: usage(1.2, 8.4, 3.6),
            committed: usage(1.2, 8.4, 3.6),
            costBeyondAllowanceUsd: 0,
            committedCostBeyondAllowanceUsd: 0,
          },
        },
      ],
      usage_reconciliation: {
        account_running_seconds: 135,
        budget_lease_seconds: 135,
        container_billed_seconds: 135,
        management_seconds: 15,
        tolerance_seconds: 5,
        included_management: true,
      },
      billing: {
        basis: "estimated",
        additional_usd: 0.42,
        limit_usd: 3,
        r2_class_a: 120,
        r2_class_b: 40,
        r2_bytes: 4096,
        r2_traffic_gb: 0.004,
        workers_requests: 5000,
        workers_cpu_ms: 12000,
        do_requests: 3000,
        container_vcpu_seconds: 1.2,
        container_memory_gib_seconds: 8.4,
        container_disk_gb_seconds: 3.6,
        note: "Synthetic estimate. Not a confirmed invoice.",
      },
      stops: [
        {
          kind: "idle",
          configured_seconds: 60,
          observed_seconds: 62,
          limit_seconds: 180,
          running_before: 1,
          running_after: 0,
          active_leases_after: 0,
          detected: true,
          notified: true,
          independent_stop: false,
          recovered: true,
        },
        {
          kind: "budget",
          configured_seconds: 0,
          observed_seconds: 1.2,
          limit_seconds: 90,
          running_before: 1,
          running_after: 0,
          active_leases_after: 0,
          denied_reason: "halted",
          detected: true,
          notified: true,
          independent_stop: false,
          recovered: true,
        },
        {
          kind: "abnormal_exit",
          configured_seconds: 0,
          observed_seconds: 0.7,
          limit_seconds: 30,
          running_before: 1,
          running_after: 0,
          active_leases_after: 0,
          detected: true,
          notified: true,
          independent_stop: false,
          recovered: true,
        },
        {
          kind: "stop_failure",
          configured_seconds: 60,
          observed_seconds: 2.5,
          limit_seconds: 60,
          running_before: 1,
          running_after: 0,
          active_leases_after: 0,
          detected: true,
          notified: true,
          independent_stop: true,
          recovered: true,
        },
      ],
      teardown: {
        completed: true,
        at: iso(end + 30_000),
        running_instances: 0,
        active_leases: 0,
        quarantined_bytes: 0,
        oldest_unsettled_seconds: null,
        checked_resources: [
          "worker",
          "workflows",
          "d1",
          "r2_buckets",
          "container_app",
          "pipelines",
          "tokens",
        ],
        residual_resources: [],
        tokens_revoked: true,
        billing_recorded: true,
      },
    },
    management: {
      gc: {
        completed: true,
        expired: 0,
        unregistered: 1,
        deleted: 3,
        deferred: 0,
        storage_before_bytes: 4096,
        storage_after_bytes: 2048,
        shared_rows_preserved: true,
      },
      clone: {
        completed: true,
        shared_rows_readable: true,
      },
      restore: {
        completed: true,
        target_separate: true,
        row_and_history_match: true,
        old_sessions_rejected: true,
      },
      audit_replay: {
        audit_query_ms: 45,
        log_replay_ms: 320,
        limit_ms: 2000,
      },
    },
    p95: {
      criteria: {
        alone_p95_ms: 20,
        load_p95_ms: 50,
        pairs: 1000,
        load: 8,
        path: 2,
      },
      probes: [
        probe({
          at: Date.parse("2026-12-26T00:15:00.000Z"),
          load: 0,
          p95: 14.2,
          base,
        }),
        probe({
          at: Date.parse("2026-12-26T00:20:00.000Z"),
          load: 8,
          p95: 18.5,
          base,
        }),
        probe({
          at: Date.parse("2026-12-26T14:15:00.000Z"),
          load: 0,
          p95: 15.1,
          base,
        }),
        probe({
          at: Date.parse("2026-12-26T14:20:00.000Z"),
          load: 8,
          p95: 19.4,
          base,
        }),
      ],
    },
  };
}

export function makeMeasuredBundle(options = {}) {
  return makeSyntheticBundle({ ...options, provenance: "measured", minutes: options.minutes ?? 1440 });
}

// Each variant is built from a fresh passing synthetic bundle and mutates one
// expected failure condition. `expectedFailure` is the failure code the verifier
// must report for the mutation.
export function makeFailureVariants() {
  const variants = [];
  const add = (name, description, expectedFailure, mutate) => {
    variants.push({
      name,
      description,
      expectedFailure,
      build() {
        const bundle = makeSyntheticBundle();
        mutate(bundle);
        return bundle;
      },
    });
  };

  add("missing_cron_workflow", "Remove one TaskWorkflow run for an expected cron minute", "missing_cron_slot", (b) => {
    b.automation.workflows.splice(1, 1);
  });
  add("duplicate_workflow_run", "Add a second TaskWorkflow run for the same minute", "duplicate_cron_slot", (b) => {
    const copy = structuredClone(b.automation.workflows[0]);
    copy.id = "wf-duplicate";
    b.automation.workflows.push(copy);
  });
  add("workflow_failed", "Mark one TaskWorkflow run as failed", "workflow_not_succeeded", (b) => {
    b.automation.workflows[2].state = "FAILED";
  });
  add("workflow_retry_limit", "Use more workflow attempts than the configured retry limit", "workflow_retry_limit_exceeded", (b) => {
    b.automation.workflows[3].attempts = 9;
    b.automation.workflows[3].retries = 8;
  });
  add("missing_workflow_timing", "Remove the end time of a successful workflow run", "incomplete_workflow_timing", (b) => {
    delete b.automation.workflows[0].ended_at;
  });
  add("unexpected_workflow_run", "Add a workflow run whose class has no cron expectation", "unexpected_workflow_run", (b) => {
    const copy = structuredClone(b.automation.workflows[0]);
    copy.id = "wf-extra-class";
    copy.class = "CollectionWorkflow";
    copy.name = "shirokumalh-gc";
    b.automation.workflows.push(copy);
  });
  add("missing_task_slot", "Remove one scheduled Task run without an explanation", "missing_task_slot", (b) => {
    b.automation.tasks.history = b.automation.tasks.history.filter(
      (r) => !(r.name === "LOAD_T" && r.scheduled_at === "2026-12-26T00:01:00.000Z"),
    );
  });
  add("duplicate_task_slot", "Add a second scheduled Task run at the same timestamp", "duplicate_task_slot", (b) => {
    const copy = structuredClone(b.automation.tasks.history.find((r) => r.name === "LOAD_T"));
    copy.run_id = runId("duplicate", 1);
    b.automation.tasks.history.push(copy);
  });
  add("task_when_false_skip_failed", "Mark an empty WHEN-false Task run as failed", "task_not_succeeded", (b) => {
    const row = b.automation.tasks.history.find((r) => r.name === "LOAD_T" && r.state === "SKIPPED");
    row.state = "FAILED";
    row.error_code = "INTERNAL_ERROR";
  });
  add("stream_double_apply", "Apply one Stream output key twice", "stream_duplicate_output", (b) => {
    const stream = b.automation.tasks.streams[0];
    stream.outputs.push({ ...stream.outputs[0], run_id: "retry-run" });
  });
  add("stream_missing_output", "Drop one expected Stream output row", "stream_missing_output", (b) => {
    const stream = b.automation.tasks.streams[0];
    stream.outputs = stream.outputs.slice(0, 1);
  });
  add("stream_diff_remaining", "Leave unconsumed Stream rows at the end of observation", "stream_diff_remaining", (b) => {
    b.automation.tasks.streams[0].remaining_diff_rows = 1;
  });
  add("stream_empty_wakes_warehouse", "Start a warehouse while WHEN is false", "empty_start_warehouse", (b) => {
    b.automation.tasks.streams[0].skipped_warehouse_starts = 1;
  });
  add("missing_child_task", "Drop the child Task runs produced by successful parents", "missing_child_task_run", (b) => {
    b.automation.tasks.history = b.automation.tasks.history.filter((r) => r.name !== "CHILD_T");
  });
  add("duplicate_child_task", "Attach two child Task runs to the same parent", "duplicate_child_task_run", (b) => {
    const child = structuredClone(b.automation.tasks.history.find((r) => r.name === "CHILD_T"));
    child.run_id = runId("child-dup", 2);
    b.automation.tasks.history.push(child);
  });
  add("retry_double_apply", "Record a retry that applied its effect twice", "retry_double_apply", (b) => {
    b.automation.retries[0].double_apply = 1;
  });
  add("missing_stop_recovery_automation", "Remove the Task stop-recovery record", "missing_stop_recovery_evidence", (b) => {
    b.automation.stop_recovery = [];
  });
  add("run_during_automation_stop", "Record a Task run during the stopped window", "stop_recovery_run_during_stop", (b) => {
    b.automation.stop_recovery[0].runs_during_stop = 1;
  });
  add("missing_retry_evidence", "Remove every explicit retry observation", "missing_retry_evidence", (b) => {
    b.automation.retries = [];
    for (const run of b.automation.workflows) {
      run.attempts = 1;
      run.retries = 0;
      if (Array.isArray(run.steps)) for (const step of run.steps) step.attempts = 1;
    }
    b.ingestion.scenarios.retry.observed = false;
    for (const run of b.ingestion.pipe_runs) {
      if (run.state === "FAILED") run.state = "SUCCEEDED";
    }
  });

  add("missing_r2_object", "Remove an R2 object referenced by a delivery", "missing_r2_object", (b) => {
    b.ingestion.r2_objects = b.ingestion.r2_objects.filter((o) => o.key !== "landing/events/batch-2.json");
  });
  add("delivery_not_delivered", "Leave a Pipelines delivery in failed state", "delivery_not_delivered", (b) => {
    b.ingestion.deliveries[1].state = "FAILED";
  });
  add("missing_ingestion_output", "Drop one delivered event from the target output", "ingestion_missing_output", (b) => {
    b.ingestion.outputs = b.ingestion.outputs.filter((o) => o.key !== "e3");
  });
  add("double_apply_ingestion_output", "Apply one delivered event twice", "ingestion_duplicate_output", (b) => {
    b.ingestion.outputs.push({ ...b.ingestion.outputs[0] });
  });
  add("coalesced_arrival_missing", "Disable the coalesced-arrival scenario evidence", "coalesced_arrival_missing", (b) => {
    b.ingestion.scenarios.coalesced_arrival.observed = false;
  });
  add("partial_failure_double_load", "Double-load the successful part during partial failure recovery", "partial_failure_double_load", (b) => {
    b.ingestion.scenarios.partial_failure.double_loaded_successful = 1;
  });
  add("partial_failure_unresolved", "Leave the failed file without a successful retry in LOAD_HISTORY", "unresolved_load_failure", (b) => {
    b.ingestion.load_history = b.ingestion.load_history.filter(
      (r) => !(r.FILE_NAME === "landing/events/batch-2.json" && r.STATUS === "LOADED"),
    );
    b.ingestion.pipe_runs = b.ingestion.pipe_runs.filter((r) => r.run_id !== "pr-3");
  });
  add("ingestion_retry_double_apply", "Record a Pipe retry that applied twice", "retry_double_apply", (b) => {
    b.ingestion.scenarios.retry.double_apply = 1;
  });
  add("empty_idle_engine_start", "Start the ingestion engine while the Pipe is idle and empty", "empty_idle_engine_starts", (b) => {
    b.ingestion.empty_idle.engine_starts = 1;
  });
  add("empty_idle_pipe_run", "Create a Pipe run on an empty idle cycle", "empty_idle_pipe_runs", (b) => {
    b.ingestion.empty_idle.pipe_runs = 1;
  });
  add("ingestion_run_during_stop", "Run a Pipe while ingestion is stopped", "ingestion_stop_recovery_run", (b) => {
    b.ingestion.scenarios.stop_recovery.runs_during_stop = 1;
  });

  add("cost_warm_pool_nonzero", "Configure a non-zero warm pool in the cost-capped environment", "warm_pool_not_zero", (b) => {
    b.cost.limits[1].rows.warm_pool = { limit: 1, used: 0, unit: "instances" };
  });
  add("cost_end_still_running", "Leave a running instance at observation end", "limits_end_not_idle", (b) => {
    b.cost.limits[1].rows.running_instances.used = 1;
  });
  add("cost_quarantined_storage", "Leave quarantined unresolved storage", "limits_end_not_idle", (b) => {
    b.cost.limits[1].rows.quarantined_storage.used = 512;
  });
  add("cost_stop_delay", "Exceed the stop-time bound for auto-stop", "stop_delay_exceeded", (b) => {
    b.cost.stops[0].observed_seconds = 181;
  });
  add("cost_stop_left_running", "Leave an instance running after a stop", "stop_left_running_instance", (b) => {
    b.cost.stops[1].running_after = 1;
  });
  add("cost_stop_left_lease", "Leave an active Budget lease after a stop", "stop_left_active_lease", (b) => {
    b.cost.stops[0].active_leases_after = 1;
  });
  add("cost_stop_missing_budget", "Omit the budget-stop observation", "missing_stop_scenario:budget_or_halt", (b) => {
    b.cost.stops = b.cost.stops.filter((s) => s.kind !== "budget");
  });
  add("cost_stop_missing_abnormal", "Omit the abnormal-exit observation", "missing_stop_scenario:abnormal_exit", (b) => {
    b.cost.stops = b.cost.stops.filter((s) => s.kind !== "abnormal_exit");
  });
  add("cost_budget_denial_missing", "Do not record the denial reason for the budget stop", "budget_denial_not_verified", (b) => {
    delete b.cost.stops.find((s) => s.kind === "budget").denied_reason;
  });
  add("cost_stop_failure_not_detected", "Fail to detect a failed container stop", "stop_failure_not_detected", (b) => {
    b.cost.stops.find((s) => s.kind === "stop_failure").detected = false;
  });
  add("cost_stop_failure_no_independent", "Fail to use the independent stop after a stop failure", "missing_independent_stop", (b) => {
    b.cost.stops.find((s) => s.kind === "stop_failure").independent_stop = false;
  });
  add("cost_stop_failure_no_notify", "Fail to notify after a stop failure", "stop_failure_not_notified", (b) => {
    b.cost.stops.find((s) => s.kind === "stop_failure").notified = false;
  });
  add("cost_budget_overage", "Exceed the Budget DO overage allowance", "budget_overage_exceeded", (b) => {
    const snap = b.cost.budget[1];
    snap.costBeyondAllowanceUsd = 2.5;
    snap.config.overageUsd = 2;
  });
  add("cost_budget_active_after_stop", "Keep an active Budget lease in a halted snapshot", "budget_snapshot_active_after_stop", (b) => {
    b.cost.budget[1].active = [
      {
        id: "lease-1",
        warehouse: "WH",
        instanceType: "lite",
        startedAt: START,
        runDeadline: START + 900_000,
        expiresAt: START + 1_200_000,
        endedAt: null,
      },
    ];
  });
  add("cost_reconcile_mismatch", "Make account, Budget and container seconds disagree", "usage_reconciliation_mismatch", (b) => {
    b.cost.usage_reconciliation.account_running_seconds = 200;
  });
  add("cost_management_not_included", "Exclude management work from the usage reconciliation", "management_usage_not_included", (b) => {
    b.cost.usage_reconciliation.included_management = false;
  });
  add("cost_billing_over_limit", "Exceed the observation cost target", "billing_limit_exceeded", (b) => {
    b.cost.billing.additional_usd = 3.5;
  });
  add("cost_billing_missing_basis", "Omit the billing basis (estimated vs confirmed)", "missing_billing_basis", (b) => {
    delete b.cost.billing.basis;
  });
  add("cost_billing_missing_r2", "Omit R2 traffic accounting", "missing_billing_field:r2_traffic_gb", (b) => {
    delete b.cost.billing.r2_traffic_gb;
  });
  add("cost_teardown_residual", "Leave a resource after teardown", "teardown_residual_resources", (b) => {
    b.cost.teardown.residual_resources = ["r2_bucket:observe-results"];
  });
  add("cost_teardown_not_checked", "Skip a resource category in teardown verification", "teardown_resource_not_checked:workflows", (b) => {
    b.cost.teardown.checked_resources = b.cost.teardown.checked_resources.filter((r) => r !== "workflows");
  });
  add("cost_teardown_not_revoked", "Leave trial tokens un-revoked after teardown", "teardown_tokens_not_revoked", (b) => {
    b.cost.teardown.tokens_revoked = false;
  });

  add("management_gc_failed", "Mark the GC run as not completed", "management_gc_not_completed", (b) => {
    b.management.gc.completed = false;
  });
  add("management_gc_storage_not_reduced", "Keep storage unchanged after a GC that deleted files", "management_gc_storage_not_reduced", (b) => {
    b.management.gc.storage_after_bytes = b.management.gc.storage_before_bytes;
  });
  add("management_clone_unreadable", "Make the CLONE shared rows unreadable", "management_clone_unreadable", (b) => {
    b.management.clone.shared_rows_readable = false;
  });
  add("management_restore_mismatch", "Make restored rows/history differ from the source", "management_restore_mismatch", (b) => {
    b.management.restore.row_and_history_match = false;
  });
  add("management_old_session", "Leave an old session accepted in the restore target", "management_restore_old_session", (b) => {
    b.management.restore.old_sessions_rejected = false;
  });
  add("management_replay_slow", "Exceed the small-configuration audit/log replay limit", "management_replay_limit_exceeded", (b) => {
    b.management.audit_replay.log_replay_ms = 2001;
  });

  add("p95_missing_morning", "Remove the morning probe pair", "missing_p95_condition:morning:alone", (b) => {
    b.p95.probes = b.p95.probes.filter((p) => p.at !== "2026-12-26T00:15:00.000Z");
  });
  add("p95_missing_night_load", "Remove the night load probe", "missing_p95_condition:night:load", (b) => {
    b.p95.probes = b.p95.probes.filter((p) => p.at !== "2026-12-26T14:20:00.000Z");
  });
  add("p95_alone_over", "Exceed the 20 ms server-side alone p95 target", "p95_alone_exceeded", (b) => {
    b.p95.probes[0].results[0].server.added_ms.p95 = 20.1;
  });
  add("p95_load_over", "Exceed the 50 ms server-side load p95 target", "p95_load_exceeded", (b) => {
    b.p95.probes[3].results[0].server.added_ms.p95 = 50.1;
  });
  add("p95_pairs_short", "Use fewer than 1,000 pairs for one condition", "p95_pairs_insufficient", (b) => {
    b.p95.probes[0].results[0].pairs = 999;
  });
  add("p95_wrong_hour", "Measure morning outside the 09:00 JST hour", "probe_outside_jst_window", (b) => {
    b.p95.probes[0].at = "2026-12-26T01:15:00.000Z"; // 10:15 JST
  });
  add("p95_missing_server", "Remove the server-side added p95 measurement", "missing_server_p95", (b) => {
    delete b.p95.probes[0].results[0].server;
  });
  add("p95_load_errors", "Record load-generator errors", "load_errors_nonzero", (b) => {
    b.p95.probes[1].load_stats.errors = 1;
  });
  add("p95_wrong_concurrency", "Use a load concurrency other than 8", "load_concurrency_mismatch", (b) => {
    b.p95.probes[1].load = 4;
  });
  add("p95_missing_placement", "Omit the actual colo placement", "missing_placement_colo", (b) => {
    delete b.p95.probes[0].placement;
  });
  add("synthetic_marked_measured_local", "Claim measured provenance with a local environment", "measured_platform_not_cloudflare", (b) => {
    b.provenance = "measured";
    b.window.end = iso(START + 24 * 60 * MINUTE);
    b.captured_at = iso(START + 24 * 60 * MINUTE + MINUTE);
    b.management.restore.completed = true;
  });
  add("measured_short_window", "Claim measured provenance with a window shorter than 24 hours", "measured_observation_too_short", (b) => {
    b.provenance = "measured";
    const measured = makeMeasuredBundle();
    b.environment = measured.environment;
    b.p95.probes = measured.p95.probes;
    // Window remains 10 minutes.
  });
  add("measured_local_probe", "Use a localhost probe base in a measured capture", "measured_p95_base_not_production", (b) => {
    const measured = makeMeasuredBundle();
    Object.assign(b, measured);
    b.p95.probes[0].base = "http://127.0.0.1:8799";
  });
  add("invalid_provenance", "Use an unknown provenance value", "invalid_provenance", (b) => {
    b.provenance = "guess";
  });

  return variants;
}
