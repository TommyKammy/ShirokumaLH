import { menu } from "./access";
import { records, type View } from "./shared";
import { button, el } from "./ui";
import {
  ACCOUNT_CHECK_SQL,
  LIMITS_SQL,
  canViewLimits,
  parseLimits,
  type LimitRow,
} from "./overview-model";
import {
  badge,
  card,
  kv,
  limitsList,
  limitsStatusBadge,
  page,
} from "./overview-ui";

function listOrNone(values: readonly string[]) {
  return values.length ? values.join(", ") : "なし";
}

export async function connections(v: View) {
  const { client, root, signal, session } = v;
  const admin = canViewLimits(session);
  const origin = typeof location !== "undefined" ? location.origin : "—";
  const { root: pageRoot, surface } = page(
    "接続と復旧",
    "現在のセッション、担当権限、費用上限と、復旧先を確認する手順をまとめています。",
    [badge(session.role ?? "ロール未選択", "ov-blue")],
  );

  const workspaceButton = button(
    "ワークシートで CURRENT_ACCOUNT() を確認",
    () => v.go("worksheet", { sql: ACCOUNT_CHECK_SQL }),
    "ov-btn sm",
  );

  const connectionCard = card(
    "接続情報",
    kv([
      ["エンドポイント", el("span", "ov-mono ov-wrap", origin)],
      ["ユーザー", session.user ?? "—"],
      ["主ロール", session.role ?? "未選択"],
      ["有効ロール", listOrNone(session.active_roles)],
      ["利用可能ロール", listOrNone(session.available_roles)],
      ["現在のウェアハウス", session.warehouse ?? "未選択"],
      ["現在のデータベース", session.database ?? "未選択"],
      ["現在のスキーマ", session.schema ?? "未選択"],
      ["アカウント名", "ワークシートの CURRENT_ACCOUNT() で確認できます。"],
      ["リージョン", "配備設定（Cloudflare の設定または Native の config.json）で確認してください。"],
      ["認証方式", "ログイン時に選択した方法（メールまたは OIDC）に従います。"],
    ]),
    el("div", "ov-actions", workspaceButton),
    el("p", "ov-hint", "この画面の情報はメタデータから表示しており、閲覧だけではウェアハウスを起動しません。"),
  );

  const permissionCard = card(
    "担当権限",
    el("div", "ov-between", el("strong", "ov-mono", session.role ?? "未選択"), badge("現在の主ロール", "ov-blue")),
    kv([
      ["有効ロール", listOrNone(session.active_roles)],
      ["アカウント権限", listOrNone(session.account_privileges)],
      ["作成権限", listOrNone(session.create_privileges)],
      [
        "ウェアハウス権限",
        session.warehouses.length
          ? session.warehouses.map((w) => `${w.name}: ${listOrNone(w.privileges)}`).join(" / ")
          : "なし",
      ],
      [
        "管理権限",
        [
          "ユーザー管理 " + (session.manages_users ? "可" : "不可"),
          "ロール所有 " + (session.owns_role ? "あり" : "なし"),
          "ポリシー " + (session.has_policy || session.policy_schemas.length ? "あり" : "なし"),
        ].join(" ／ "),
      ],
      ["Task・Pipe の停止・再開", "運用概要の各項目に表示される操作権限に従います"],
      ["費用上限の表示", admin ? "可（ACCOUNTADMIN）" : "不可（ACCOUNTADMIN が必要）"],
    ]),
    el(
      "div",
      "ov-actions",
      button("運用概要を開く", () => v.go("overview"), "ov-btn sm"),
    ),
  );

  const costCard = el("section", "ov-card");
  const costHeading = el("h2", "", "費用上限");
  costCard.append(costHeading);
  const costBody = el("div");
  costCard.append(costBody);

  if (!admin) {
    costCard.append(
      el(
        "p",
        "ov-muted",
        "費用上限と使用量は ACCOUNTADMIN の有効なロールでのみ表示できます。権限のない利用者には上限・使用量を表示しません。",
      ),
    );
    if (session.available_roles.includes("ACCOUNTADMIN")) {
      costCard.append(
        el("p", "ov-hint", "上部のロール選択で ACCOUNTADMIN に切り替えると、この画面で確認できます。"),
      );
    } else if (menu(session).includes("roles")) {
      costCard.append(
        el(
          "div",
          "ov-actions",
          button("ロールとユーザーを開く", () => v.go("roles"), "ov-btn sm"),
        ),
      );
    }
    costBody.append(
      el(
        "p",
        "ov-hint",
        "上限の変更は管理者が配備設定で行います。この画面からは変更できません。",
      ),
    );
  } else {
    costBody.append(el("p", "ov-muted", "費用上限と使用量を読み込んでいます…"));
    const controller = new AbortController();
    const abort = () => controller.abort(signal.reason);
    if (signal.aborted) abort();
    else signal.addEventListener("abort", abort, { once: true });
    const renderLimits = async () => {
      try {
        const rows: LimitRow[] = parseLimits(
          records(await client.sql(LIMITS_SQL, { signal: controller.signal })),
        );
        if (controller.signal.aborted || signal.aborted) return;
        costBody.replaceChildren(
          el("div", "ov-actions", limitsStatusBadge(rows)),
          limitsList(rows),
          el(
            "p",
            "ov-hint",
            "上限の変更は管理者が配備設定で行います。この画面からは変更できません。",
          ),
        );
      } catch {
        if (controller.signal.aborted || signal.aborted) return;
        costBody.replaceChildren(
          el(
            "p",
            "ov-danger",
            "費用上限と使用量を取得できませんでした。画面上部のロールを確認して、もう一度開いてください。",
          ),
        );
      } finally {
        signal.removeEventListener("abort", abort);
      }
    };
    void renderLimits();
  }

  const recovery = el("section", "ov-card ov-recovery");
  recovery.setAttribute("aria-label", "復旧先の確認手順");
  recovery.append(
    el("h2", "", "復旧先の確認手順"),
    el(
      "p",
      "ov-muted",
      "この画面では復旧先の設定値を次の手順で確認します。環境ごとに対象を特定し、配布手順書の相対ファイル名をたどって進めてください。復元先は必ず新しい空の領域を使い、元環境は削除・上書きしません。",
    ),
    el("p", "ov-hint", "現在の画面: " + origin + " ／ ユーザー " + (session.user ?? "—") + " ／ ロール " + (session.role ?? "未選択")),
  );

  const recoveryGrid = el("div", "ov-cards ov-recovery-grid");

  const nativePane = el(
    "section",
    "ov-recovery-pane",
    el("h3", "", "Native（単一ホスト版）"),
    el(
      "p",
      "ov-hint",
      "手順書: ",
      el("code", "", "deploy/native/README.md"),
      "（「バックアップと更新」「空の環境へ復元」）、",
      el("code", "", "docs/ops/stage3d-update-restore.md"),
      "（#restore / #resume-reconcile）",
    ),
    el(
      "p",
      "ov-muted",
      "対象の特定: 復元先は未作成のインスタンスディレクトリ（例: $HOME/lake-restored）と新しい専用ボリュームです。元のインスタンス・プロジェクト・ボリュームを指定しないでください。init は実行しません。",
    ),
    el(
      "ol",
      "ov-step-list",
      el(
        "li",
        "",
        "元環境の入口・定期ジョブ・回収を止め、SHOW OPERATIONS の未決着、表の件数・代表値・権限・監査のクエリ ID を記録します。",
      ),
      el(
        "li",
        "",
        "アーカイブと鍵を別の保護された場所に用意し、",
        el("code", "", "node deploy/native/stack.mjs restore \"$restored\" \"$archive\" \"$key\""),
        " で新しい空のディレクトリへ復元します。続けて ",
        el("code", "", "up \"$restored\""),
        " と ",
        el("code", "", "status \"$restored\""),
        " を確認します。",
      ),
      el(
        "li",
        "",
        "SQLite の整合性・正本の連番・セッション失効・認証秘密の更新を確認し、旧トークンが拒否されることを確かめます。",
      ),
      el(
        "li",
        "",
        "入口を管理者だけに制限して再ログインし、事前に控えた表・行・権限・履歴・操作 ID を照合します。未決着は操作の確認で照合し、必要なら ",
        el("code", "", "ALTER OPERATION '<ID>' RECONCILE"),
        " を実行します。",
      ),
      el(
        "li",
        "",
        "RESTORING が残る環境やエラー終了したアーカイブでは起動せず、原因を解消して別の空の名前で再試行します。",
      ),
    ),
  );

  const workersPane = el(
    "section",
    "ov-recovery-pane",
    el("h3", "", "Workers（Cloudflare）"),
    el(
      "p",
      "ov-hint",
      "手順書: ",
      el("code", "", "deploy/cloudflare/README.md"),
      "（「更新・障害復旧の確認項目」）、",
      el("code", "", "docs/ops/cloudflare-restore.md"),
      "、",
      el("code", "", "docs/ops/stage3d-update-restore.md"),
      "（#restore / #resume-reconcile）",
    ),
    el(
      "p",
      "ov-muted",
      "対象の特定: 復元のたびに新しい16バイトの ACCOUNT_RESTORE_ID（小文字16進32桁）、新しい結果用 R2 バケット、新しい表 UUID、分離した Worker・DO・D1・Warehouse・R2・カタログ・監査名前空間を使います。元カタログ・元 R2・元 DO・D1 は保持します。",
    ),
    el(
      "ol",
      "ov-step-list",
      el(
        "li",
        "",
        "入口・外部の書き手・回収と compaction を止め、Warehouse を停止します。SHOW LIMITS で稼働・隔離・未決着を確認し、監査キューの配送完了を待ちます。",
      ),
      el(
        "li",
        "",
        "配布手順 ",
        el("code", "", "deploy/cloudflare/restore_iceberg.py"),
        " と ",
        el("code", "", "deploy/cloudflare/restore-account.mjs"),
        "（大容量は ",
        el("code", "", "deploy/cloudflare/transfer-account.mjs"),
        "）を使い、新しいバケットへ UUID を新規発行して stage/index.json を作成します。既存キーを上書きしないよう If-None-Match: * で配置します。",
      ),
      el(
        "li",
        "",
        "空の復元先カタログへ必要な名前空間と表を登録し、events_archive と events を追記専用で接続します。同じ表 UUID の 409 や登録先の競合があれば上書きせず停止します。",
      ),
      el(
        "li",
        "",
        "復元先の D1 にだけ ",
        el("code", "", "deploy/clear-auth.sql"),
        " を適用して認証秘密を交換し、",
        el("code", "", "deploy/cloudflare/config.mjs"),
        " で ACCOUNT_RESTORE_ID と新しい結果用バケットを指定して設定を生成します。旧セッション失効を確認します。",
      ),
      el(
        "li",
        "",
        "入口を閉じたまま再ログインし、権限・表・行・履歴・監査・操作 ID・新規 Pipelines 書き込みを照合します。未決着操作が残る間は公開・書込み再開・GC・削除を保留します。",
      ),
    ),
  );
  recoveryGrid.append(nativePane, workersPane);
  recovery.append(recoveryGrid);

  const overwriteSafety = el(
    "div",
    "ov-recovery-safety",
    el("h3", "", "誤上書き防止（復元前に確認する）"),
    el(
      "ul",
      "ov-bullet-list",
      el(
        "li",
        "",
        "対象の環境・プレフィックス・インスタンスディレクトリ・ACCOUNT_RESTORE_ID・プロジェクト／ボリューム／表 UUID を照合します。既存の名前・ID・リソースに一致したら復元を中止します。",
      ),
      el(
        "li",
        "",
        "復元先は新しく分離した空の領域だけを使います。元のカタログ・R2／S3 バケット・DO・D1・ボリュームは保持し、失敗しても削除しません。",
      ),
      el(
        "li",
        "",
        "アーカイブと復号鍵は別々の保護された場所に置きます。エラー終了したアーカイブ、RESTORING が残る環境、既存の復元先を上書きしません。",
      ),
      el(
        "li",
        "",
        "復元先の入口は照合が終わるまで閉じ、管理者だけに制限します。旧認証秘密を再利用せず、旧トークンと旧セッションが拒否されることを確認します。",
      ),
    ),
  );
  recovery.append(overwriteSafety);

  const resumeReconcile = el(
    "div",
    "ov-recovery-resume",
    el("h3", "", "書込み再開後の差分（旧環境へ単純に戻さない）"),
    el(
      "p",
      "ov-muted",
      "書込みを再開した後は、旧環境への切り戻し・接続先の変更・バックアップによる上書きを行いません。再開先を正本として固定し、両環境の差分を照合してから確定します。詳細は ",
      el("code", "", "docs/ops/stage3d-update-restore.md"),
      " の #resume-reconcile を確認してください。",
    ),
    el(
      "ol",
      "ov-step-list",
      el(
        "li",
        "",
        "正本を固定する: 書込みを再開した環境、再開時刻、版、復旧 ID、最後に確認した操作 ID と監査位置を記録します。旧環境は読み取り専用または停止のままにします。両環境で書き込みを受け付けた疑いがある場合は、両方の入口と定期実行を止め、データと証跡を上書きせず保持します。",
      ),
      el(
        "li",
        "",
        "差分を集める: 両環境から同じ条件で操作 ID・クエリ ID・監査イベント ID と時刻、未決着操作（SHOW OPERATIONS）、Iceberg の表 UUID・メタデータ位置・スナップショット・参照ファイル・行数・決定的なチェックサムを取得します。Workers は Account DO 正本・D1 の認証／権限／操作台帳・監査名前空間・Pipelines の配送遅延、Native は SQLite／PostgreSQL の正本と認証・S3／Lakekeeper のカタログ・監査履歴を確認します。",
      ),
      el(
        "li",
        "",
        "操作を分類して確定する: 正本に確定した書き込みだけなら旧環境を凍結して保持します。再送が必要なら同じ操作 ID・同じ SQL・同じ実行条件で再送し、二重反映がないことを結果・Iceberg の証跡・監査で確認します。未決着は操作の確認と物理証跡を照合し、必要なら ALTER OPERATION '<ID>' RECONCILE を実行します。",
      ),
      el(
        "li",
        "",
        "両環境に確定した書き込みがある場合や不明な操作がある場合は、自動でマージ・上書きせず、正本を一つに決めて差分を明示的に再適用するか、両環境を保持したまま保留して調査します。不明な間は削除・GC・公開・旧環境の撤去を止めます。",
      ),
      el(
        "li",
        "",
        "正本・再開時刻・差分・再適用した操作 ID・未解決事項・照合結果を秘密なしで記録し、照合完了まで旧環境を撤去しません。",
      ),
    ),
  );
  recovery.append(resumeReconcile);

  const recoveryActions = el("div", "ov-actions");
  recoveryActions.append(
    button("操作の確認を開く", () => v.go("operations"), "ov-btn sm pri"),
    button("クエリ履歴を開く", () => v.go("history"), "ov-btn sm"),
  );
  if (menu(session).includes("audit")) {
    recoveryActions.append(button("監査ログを開く", () => v.go("audit"), "ov-btn sm"));
  }
  if (menu(session).includes("warehouses")) {
    recoveryActions.append(button("ウェアハウスを開く", () => v.go("warehouses"), "ov-btn sm"));
  }
  recovery.append(
    recoveryActions,
    el(
      "p",
      "ov-hint",
      "手順の確認後も未決着操作・履歴・監査への確認はこの画面のボタンから移動できます。復旧先の設定値そのものは配備設定と手順書で照合してください。",
    ),
  );

  const grid = el("div", "ov-cards", connectionCard, permissionCard, costCard);
  surface.append(grid, recovery);
  root.replaceChildren(pageRoot);
}
