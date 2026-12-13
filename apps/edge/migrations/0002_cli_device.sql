-- 1A-08。Better Auth と同じ DB で承認の競合・期限・一回限りの交換を扱う。
-- 提示されたコード、アクセストークン、Web セッションの値はそのまま保存しない。
CREATE TABLE IF NOT EXISTS cli_device (
  device_hash TEXT PRIMARY KEY,
  code_hash TEXT NOT NULL UNIQUE,
  origin TEXT NOT NULL,
  scope TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending',
  expires_at INTEGER NOT NULL,
  next_poll INTEGER NOT NULL DEFAULT 0,
  poll_ms INTEGER NOT NULL,
  early INTEGER NOT NULL DEFAULT 0,
  auth_user TEXT REFERENCES user(id) ON DELETE CASCADE,
  reviewer TEXT,
  identity_hash TEXT,
  user_id TEXT,
  token_hash TEXT UNIQUE
);
CREATE INDEX IF NOT EXISTS cli_device_expiry ON cli_device (expires_at);
CREATE TABLE IF NOT EXISTS cli_attempts (
  bucket TEXT PRIMARY KEY,
  expires_at INTEGER NOT NULL,
  attempts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS cli_attempts_expiry ON cli_attempts (expires_at);
