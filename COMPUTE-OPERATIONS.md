# Tenant compute for workspace reindexing

[日本語](#テナント内ノードで再インデックスする)

Enterprise operators can use nodes they trust to compute embeddings for workspace reindex requests.
Use only nodes operated by the same tenant: a claimed chunk contains the workspace text selected by `x-embed`, and the server validates the result's structure without recomputing the vectors.

## Set up the worker and register a node

1. Add `worker-target:tenant:<tenant-id>` to `settings.worker_targets` and start a worker with `yorishiro start --worker=worker-target:tenant:<tenant-id>`.
   This worker prepares the chunks, provides fallback when no eligible node can take a chunk, and publishes the finished index.
2. Set the workspace assignment with `PUT /api/workspace/worker-class` and `{"worker_class":"tenant_private"}`.
3. With the node owner's IAM credential, call `POST /api/compute/nodes` with `{"model":"<workspace-model>","capacity":1}`.
   Use a `YKIA…` key ID and its secret with HTTP Basic authentication, or a `YSIA…` temporary Bearer token.
   Configure the node to run the same model as the workspace provider.
4. Save the returned `node_id` and `generation` as `{"node_id":"<node-id>","generation":1}` using the actual generation from the response.
   Send this session to `POST /api/compute/nodes/renew` before `lease_until`.
   A lease lasts five minutes.

The node owner needs `compute:RegisterComputeNode` and `compute:UpdateComputeNode` on the tenant, and `compute:ClaimComputeChunk` and `compute:CompleteComputeChunk` on the workspace.
For chunk requests, select the workspace with `x-workspace-id` when the tenant has more than one workspace.

## Request and process a reindex

1. Request a reindex with `POST /api/migration-jobs/reindex` or the MCP tool `reindex_workspace`.
   Check the parent job at `GET /api/migration-jobs/{job_id}`.
2. Send the session to `POST /api/compute/chunks/next`.
   If the response is `null`, wait and try again.
3. Send the session to `POST /api/compute/chunks/{chunk_id}/claim`.
   If the response is `null`, return to `/api/compute/chunks/next`.
   Save the returned `attempt` and inputs until the chunk finishes; while the session is active, repeating the claim can recover a lost response.
   Embed `document_prefix` followed by each input's `text`.
4. Send `session`, `chunk_id`, `attempt`, `model` and `vectors` to `POST /api/compute/chunks/submit`.
   Each vector entry contains `entity_id`, the unchanged `sync_token`, and `vector` with exactly `dimensions` finite coordinates.
   A `true` response means the result is staged; the index changes only after the parent job publishes every chunk together.

## Set a daily token limit

To cap contributed compute, set `YORISHIRO_COMPUTE_DAILY_TOKEN_LIMITS` to a JSON object that maps tenant UUIDs to nonnegative token limits.
Set the same values on every API instance. Tenants absent from the object have no daily cap.
The server counts the input when a node claims a chunk and reserves that count against the UTC day.
A claim that would exceed the cap returns `null`. Current attempts can submit results, and new attempts can claim against the next UTC day's allowance.
The cap applies to contributed nodes. Tenant-private fallback follows the workspace's existing worker policy.

## Stop, remove, or recover a node

| If you need to… | Do this |
|---|---|
| Stop taking new work | Send the session to `POST /api/compute/nodes/stop`. The node can submit work it has already claimed before its lease expires. |
| Remove a node permanently | Send the session to `POST /api/compute/nodes/remove`. The node can finish already claimed work before lease expiry, but it cannot renew or rejoin. |
| Resume after a stop or lease expiry | Send the old session to `POST /api/compute/nodes/rejoin`; use the returned generation and discard work from the old generation. Wait for current work to finish before rejoining a stopped node. |
| Release a chunk the node cannot compute | Send `session`, `chunk_id`, and `attempt` to `POST /api/compute/chunks/fail`. The reporting node cannot immediately take the same chunk again. |

After lease expiry, another node or the tenant-private worker can take unfinished work.
A chunk gets at most three node attempts; after those attempts are no longer usable, only the tenant-private worker can finish it.
If that worker is unavailable and no node can take the chunk, the job waits.
When workspace inputs change, the worker replaces the outdated snapshot and retries.

## Inspect a waiting job

The node owner can call `GET /api/compute/nodes/{node_id}` with `compute:GetComputeNode` to see the lease, model, capacity, occupied slots, and available slots.
The server operator can print the same fields with `yorishiro task inspect_compute_node node_id:<node-id>`.
A stopped or removed node has no available slots, even while it finishes current work.
In server logs, count `compute_chunk_claimed`, `compute_chunk_failed`, and `compute_chunk_fallback` events for claims, failure reports, and completed fallbacks.
The `retry` field on `compute_chunk_claimed` identifies claims after the first attempt.
Use `compute_chunk_fallback_selected` to count decisions to try the fallback, including attempts that do not finish.
If a job keeps waiting, check the workspace model, lease and capacity, and whether a worker serves `worker-target:tenant:<tenant-id>`.
Contact the deployment operator with the tenant, job, and node IDs; omit credentials, input text, and vectors.

## テナント内ノードで再インデックスする

Enterprise では、テナント内のノードで再インデックス用の埋め込みを計算できます。
初めて使う場合は「ワーカーとノードの準備」と「再インデックスの実行」を順に確認してください。

1. テナント自身が管理するノードだけを使います。
   ノードには `x-embed` で指定したフィールドのテキストが渡ります。
   サーバーはベクトルの形式を確認しますが、計算はやり直しません。
2. ノードとワークスペースで同じモデルを使います。
3. テナント専用ワーカーを起動します。
   ワーカーは、ノードが取得できない作業を引き受け、全件の計算が終わると検索インデックスに反映します。

### ワーカーとノードの準備

1. `settings.worker_targets` に `worker-target:tenant:<tenant-id>` を追加します。
2. `yorishiro start --worker=worker-target:tenant:<tenant-id>` でテナント専用ワーカーを起動します。
3. `PUT /api/workspace/worker-class` に `{"worker_class":"tenant_private"}` を送ります。
4. ノードの所有者として `POST /api/compute/nodes` に `{"model":"<ワークスペースのモデル名>","capacity":1}` を送ります。
   HTTP Basic 認証では `YKIA…` のキー ID とシークレットを使います。
   `YSIA…` の一時トークンを使う場合は Bearer 認証を指定します。
5. レスポンスの `node_id` と `generation` を保存します。
   `lease_until` の前に、この2項目を JSON オブジェクトにして `POST /api/compute/nodes/renew` へ送ります。
   リースは5分です。

ノード所有者には、テナントの `compute:RegisterComputeNode` と `compute:UpdateComputeNode`、ワークスペースの `compute:ClaimComputeChunk` と `compute:CompleteComputeChunk` が必要です。
複数のワークスペースがあるテナントでは、チャンクを操作するときに `x-workspace-id` を指定します。

### 再インデックスの実行

1. `POST /api/migration-jobs/reindex` または MCP の `reindex_workspace` で再インデックスを依頼します。
   `GET /api/migration-jobs/{job_id}` で親ジョブの状態を確認できます。
2. `POST /api/compute/chunks/next` に `node_id` と `generation` を送ります。
   `null` が返ったら、時間をおいてもう一度確認します。
3. `POST /api/compute/chunks/{chunk_id}/claim` に同じ値を送ります。
   `null` が返ったら `/api/compute/chunks/next` に戻ります。
   結果を送るまでレスポンスの `attempt` と入力を保持します。
   レスポンスを取り損ねた場合、ノードが有効な間は同じリクエストで取得し直せます。
4. 各入力の `text` の前に `document_prefix` を付けてベクトルを計算します。
5. `POST /api/compute/chunks/submit` に `session`、`chunk_id`、`attempt`、`model`、`vectors` を送ります。
   `vectors` の各要素に `entity_id`、変更していない `sync_token`、有限値を `dimensions` 個並べた `vector` を含めます。
   `true` が返ると結果が保存されます。
   検索インデックスへの反映は、親ジョブで全チャンクの処理が終わったときにまとめて行います。

### 日次トークン上限を設定する

ノードの利用量を制限するには、テナント UUID をキー、日次トークン上限を値とする JSON オブジェクトを `YORISHIRO_COMPUTE_DAILY_TOKEN_LIMITS` に設定します。
上限には 0 以上の整数を指定し、すべての API インスタンスに同じ設定を適用します。
設定に含まれないテナントには日次上限がありません。
ノードがチャンクを取得すると、サーバーが入力のトークン数を算出し、その UTC 日付の利用枠を予約します。
上限を超える取得には `null` が返ります。取得済みの試行は結果を送信でき、UTC 日付が変わると翌日の利用枠で取得できます。
日次上限の対象はノードです。テナント専用ワーカーが引き継ぐ条件は、ワークスペースのワーカー設定に従います。

### 停止・除外・復旧

| 行いたいこと | 操作 |
|---|---|
| 新しい作業の受付を止める | `POST /api/compute/nodes/stop` にセッションを送ります。取得済みの結果はリース期限まで送信できます。 |
| ノードを恒久的に除外する | `POST /api/compute/nodes/remove` にセッションを送ります。取得済みの結果はリース期限まで送信できますが、リースの更新や再参加はできません。 |
| 停止や期限切れの後に再参加する | `POST /api/compute/nodes/rejoin` に以前のセッションを送り、新しい `generation` を使います。以前の世代で取得した作業は破棄します。停止中の作業を完了させる場合は、結果を送ってから再参加します。 |
| 計算できないチャンクを手放す | `POST /api/compute/chunks/fail` に `session`、`chunk_id`、`attempt` を送ります。報告したノードは、同じチャンクをすぐには取得できません。 |

リースが切れると、別のノードかテナント専用ワーカーが未完了の作業を引き受けます。
ノードでの試行はチャンクごとに3回までです。
3回目の試行で完了できなかったチャンクは、テナント専用ワーカーが引き受けます。
チャンクを引き受けられるノードやワーカーがなければ、ジョブは待機します。
ワークスペースの入力が変わった場合は、ワーカーが新しい入力でやり直します。

### ジョブが待機し続けるとき

ノードの所有者は `compute:GetComputeNode` の権限で `GET /api/compute/nodes/{node_id}` を呼べます。
リース、モデル、同時に処理できる件数、処理中の件数、空き枠を確認してください。
サーバー運用者は `yorishiro task inspect_compute_node node_id:<node-id>` で同じ項目を表示できます。
停止中や除外済みのノードは、取得済みの作業を処理していても新しい作業を取れません。

| 確認したいこと | ログのイベント |
|---|---|
| ノードが作業を取得した回数 | `compute_chunk_claimed`。`retry` が `true` なら再試行です。 |
| ノードが計算に失敗したと報告した回数 | `compute_chunk_failed` |
| 専用ワーカーが引き継ぎを試みた回数 | `compute_chunk_fallback_selected` |
| 専用ワーカーが引き受けて完了した回数 | `compute_chunk_fallback` |

待機が続く場合は、ワーカーが `worker-target:tenant:<tenant-id>` を処理しているか確認してください。
運用担当者に問い合わせる場合は、テナント、ジョブ、ノードの ID を伝えます。
認証情報、入力テキスト、ベクトルは含めないでください。

| 用語 | 意味 |
|---|---|
| チャンク | ワークスペースのデータを分割した再インデックスの作業単位 |
| リース | ノードが作業を取得し、結果を送信できる期限 |
| セッション | ノード ID と世代番号の組み合わせ |
