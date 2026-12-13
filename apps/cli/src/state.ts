import { createHash } from "node:crypto";
import { closeSync, constants, fstatSync, lstatSync, mkdirSync, openSync, type Stats } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { CliError } from "./options";

function digest(value: string) {
  return createHash("sha256").update(value).digest("hex");
}

function checkPrivate(entry: Stats, directory: boolean) {
  if (
    !(directory ? entry.isDirectory() : entry.isFile() && entry.nlink === 1) ||
    (process.getuid && (entry.uid !== process.getuid() || (entry.mode & 0o077) !== 0))
  ) throw new CliError("保存先を本人だけが使えるようにしてください（ディレクトリ 0700、ファイル 0600）。");
}

// 接続先ごとに別のファイルを使う。SQL セッションを共有する並列呼び出しによる
// USE ROLE 等の割り込みを防ぐ。プロセスが異常終了しても SQLite のロックは残らない。
export class State {
  readonly #db: DatabaseSync;

  constructor(origin: string, home = process.env.SHIROKUMALH_HOME ?? join(homedir(), ".shirokumalh")) {
    mkdirSync(home, { recursive: true, mode: 0o700 });
    checkPrivate(lstatSync(home), true);
    const path = join(home, digest(origin) + ".sqlite");
    const fd = openSync(path, constants.O_CREAT | constants.O_RDWR | constants.O_NOFOLLOW, 0o600);
    try {
      checkPrivate(fstatSync(fd), false);
    } finally {
      closeSync(fd);
    }
    const db = new DatabaseSync(path);
    try {
      db.exec("PRAGMA locking_mode=EXCLUSIVE; PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;");
      // 読み込みだけのコマンドでも最初に排他ロックを確保する。
      db.exec("BEGIN EXCLUSIVE; CREATE TABLE IF NOT EXISTS login(id INTEGER PRIMARY KEY, token TEXT, expires INTEGER);" +
        "CREATE TABLE IF NOT EXISTS operations(id TEXT PRIMARY KEY, hash TEXT NOT NULL); COMMIT;");
    } catch {
      db.close();
      throw new CliError("接続先の保存領域を開けません。同じ接続先を使う別の CLI があれば終了してください。");
    }
    this.#db = db;
  }

  close() {
    this.#db.close();
  }

  // 念のため端末の時計で期限切れと判断したトークンもサーバーで失効させる。
  token(forRevocation = false) {
    const row = this.#db.prepare("SELECT token FROM login WHERE id=1 AND expires>?").get(forRevocation ? 0 : Date.now());
    return typeof row?.token === "string" ? row.token : undefined;
  }

  save(token: string, expires: number) {
    this.#db.prepare("INSERT OR REPLACE INTO login VALUES(1,?,?)").run(token, expires);
  }

  clear() {
    this.#db.exec("DELETE FROM login");
  }

  // SQL、書式、実行者は平文で残さない。送信の前にコミットし、ログアウトしても消さない。
  remember(id: string, context: string, sql: string, resume: boolean) {
    const hash = digest(JSON.stringify([id, context, sql]));
    const row = this.#db.prepare("SELECT hash FROM operations WHERE id=?").get(id);
    if (row && row.hash !== hash)
      throw new CliError("OPERATION_ID_CONFLICT 最初の利用者・ロール・ウェアハウス・DB・スキーマ・書式・タイムゾーンと SQL を確認してください。");
    if (resume && !row) throw new CliError("この接続先に元の操作の記録がありません。status で状態を確認してください。");
    if (!row) this.#db.prepare("INSERT INTO operations VALUES(?,?)").run(id, hash);
  }
}
