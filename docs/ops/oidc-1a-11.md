# 1A-11　OIDC の接続確認

[段階1の計画](../plans/stage-1.md)に従い、試験用 IdP の結果と実在の発行者での本番接続を分けて記録する。

## mock-idp を使うローカル結合試験

リポジトリのルートで実行する。Node.js 24 以降、pnpm、Rust（`wasm32-unknown-unknown`）、Go 1.24.1 以降、Bash が必要。初回は [mock-idp の固定版](https://github.com/ssojet/mock-idp/tree/2f03e2b377d732929d0990855038e757e2743291) と依存モジュールの取得にネットワークを使う。Docker、カタログ、Cloudflare アカウントは不要。

```bash
pnpm install --frozen-lockfile
pnpm --filter @shirokumalh/web exec playwright install chromium --only-shell
scripts/mock-idp.sh
```

インストール済みの Chrome を使う場合は Chromium のインストールを省き、実行ファイルを指定する。macOS の例を示す。

```bash
CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" scripts/mock-idp.sh
```

[起動スクリプト](../../scripts/mock-idp.sh)が Web・エッジをビルドし、[ブラウザ試験](../../apps/web/test/mock-idp.mjs)が模擬 Okta・Entra ID のそれぞれで Node と Wrangler を順に起動する。すべてループバックの空きポートを使う。認証 DB とアプリ登録は組み合わせごとに分ける。Wrangler は一時ディレクトリの設定とローカル D1・DO を使い、既存の `.dev.vars` は読み込まない。試験用の署名鍵・クライアント秘密は再利用しない。

4 組すべてに `OK` が出て終了コードが 0 なら合格。確認する項目は次のとおり。

1. 一般登録と開発用セッションを閉じ、未認証の開発用セッション要求が 401 になる。ブラウザで「IDプロバイダでログイン」を選び、認可コード、PKCE S256、コールバック URI を確認する。
2. 一般利用者（Okta は Bob、Entra ID はメール属性のない Dave）は 202 で登録待ちとなり、SQL トークンが発行されない。
3. 別のブラウザコンテキストで、指定した Alice が最初の管理者になる。`SHOW REGISTRATIONS` の発行者と主体を照合する。模擬 Entra ID の `sub` はアプリ別の値。試験内の計算式は模擬データ専用。
4. 管理者の `CREATE USER ... FROM REGISTRATION` 後に本人が「登録状況を確認」を押すと 201 になり、ワークシートが開く。
5. 新しいブラウザコンテキストで模擬 IdP の認可エンドポイントが一度だけ 503 を返す。コールバックとセッション作成が発生せず、未ログインのまま。再試行で同じ利用者としてログインし、`SHOW PARAMETERS` が成功する。

既存の [契約試験](../../scripts/contracts.sh) は従来の試験用発行者で実行する。この追加試験は独立しており、ウェアハウス起動、マスキング、監査配送、CLI・MCP は対象外。

## Google OIDC の本番接続に向けた準備

### Google 側で事前に用意するもの

1. Google Cloud のプロジェクトと、Google Auth Platform の設定・クライアント作成ができる権限を用意する。検証専用のプロジェクトを推奨する。
2. [Branding と Audience](https://developers.google.com/workspace/guides/configure-oauth-consent) にアプリ名、サポート用メール、開発者の連絡先を登録する。個人の Google アカウントで検証する場合は External・Testing を選ぶ。今回の要求は `openid profile email` のみ。[Google の基本情報スコープの例外](https://support.google.com/cloud/answer/15549945?hl=en)により、テストユーザー一覧だけでは検証者を制限できない。
3. 本人がログインできる管理者用アカウントを 1 つ、登録待ちと承認も試す場合は別の一般利用者用アカウントを 1 つ用意する。組織のアカウントは組織のアプリ利用制限も確認する。
4. [Clients](https://console.cloud.google.com/auth/clients) で「ウェブ アプリケーション」の OAuth クライアントを作成する。クライアント ID とシークレットを保存する。シークレットはリポジトリ外の秘密管理機構か本人のみ読めるファイルに置き、チャット、Git、コマンドライン、試験記録に含めない。

### 検証用の HTTPS ホストを決めた後

- [配布手順](../../deploy/cloudflare/README.md)で使う Edge の `origin` を決め、[承認済みのリダイレクト URI](https://developers.google.com/identity/protocols/oauth2/web-server) に `https://<検証用ホスト>/api/auth/callback/oidc` を登録する。ホスト名とパスを完全一致させ、末尾にスラッシュを足さない。
- Cloudflare Access 等で検証者を制限し、Google からブラウザが同じホストに戻れることを確認する。既存の `browser.mjs --cloudflare` はメール認証専用で外部への遷移を遮断するため、Google へのサインインは本人がブラウザで行う。Access のサービス用ヘッダーを Google に送らない。
- 最初の管理者の [Google の `sub`](https://developers.google.com/identity/openid-connect/openid-connect) が不明なら、配布前に同じクライアントで本人がログインし、検証済みの ID トークンから対象アカウントの `sub` を確認する。ローカルで事前確認する場合は専用のコールバック（例 `http://localhost:8798/api/auth/callback/oidc`）も一時登録し、終了後に削除する。メールアドレスから推測しない。ID トークンを外部サイトやチャットに貼らない。

| [配布設定](../../deploy/cloudflare/config.mjs) | 設定値 |
|---|---|
| `site.json` の `origin` | 検証用 Edge の HTTPS オリジン |
| `issuer` | `https://accounts.google.com` |
| `clientId` | Google の OAuth クライアント ID |
| `adminSubject` | 本人確認済みの管理者の `sub` を文字列で指定 |
| Edge 用の秘密ファイルの `OIDC_CLIENT_SECRET` | OAuth クライアントのシークレット |

[本番判定手順](production-1a-11.md)に沿って実際のログインと登録・承認を記録する。[認証実装](../../apps/edge/src/auth/auth.ts)は設定した発行者と ID トークンの `iss` の完全一致を要求する。Google は `accounts.google.com` 形式も仕様に記載しているため、実際の発行者との一致を確認する。検証後は一時設定を撤去し、使い捨てのクライアントは削除する。

### 一般利用者の承認から3経路の監査照合まで

[Cloudflare での実測例](../measurements/1a-11-exit.md#google-oidc-と3経路の試験)では、Access の検証者とアプリの Google 利用者を別に扱った。同じブラウザでアプリの利用者を切り替える場合は、アプリからログアウトしてから次の Google アカウントを選ぶ。

1. 一般利用者で登録待ちを確認する。管理者の `SHOW REGISTRATIONS` で対象の申請を照合し、`CREATE USER … FROM REGISTRATION` で承認する。申請 ID と Google の主体は記録に残さない。専用ロールには対象 WH・DB・スキーマの USAGE と試験表の SELECT を付与し、既定のロール、WH、名前空間を設定する。
2. 合成データを1行だけ用意し、列マスク設定前後の値を比較する。一般利用者で再ログインし、Web の主ロール、副ロールと WH を確認する。CLI は `login --scope sql:read` の端末コードを本人が確認し、MCP は認可コードと PKCE S256 で `openid sql:read` に同意して `whoami` を確認する。いずれも同じ利用者で行う。
3. 各経路で同じ SELECT を実行し、マスク済みの全行と応答のクエリ ID を控える。管理操作の拒否も検査する。本人の履歴と管理者の `SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY` で、3件の ID、経路、利用者、ロール、WH、状態を照合する。拒否は経路別にエラーコードを、ログインは `LOGIN_HISTORY` を確認する。配送途中の件数だけで合格にしない。
4. CLI とアプリからログアウトし、WH 停止と `SHOW LIMITS` を確認する。元の設定に戻す前に、他の検証タブでも認証セッションが終了したことを確認する。元の環境へ戻した後は管理者で `SHOW USERS`、`SHOW ROLES`、`SHOW REGISTRATIONS` を確認する。未承認の申請があれば権限の有無と期限を記録する。
