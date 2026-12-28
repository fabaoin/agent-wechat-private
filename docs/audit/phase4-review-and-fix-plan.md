# Agent WeChat Phase 4：缺陷复核与修复准备

基准提交：`06ecc2f2def6cee634e3f5df248ac4eb4d7bfb31`

本阶段只输出复核结果和修复计划，不修改代码。所有测试方案均使用 mock upstream、合成数据和隔离数据库。

## 1. 复核结论摘要

第三阶段列出的 A 类问题需要重新分级。真正有充分源码证据、且能构造最小触发条件的缺陷主要是连接与任务生命周期问题。部分持久化问题已有可靠幂等恢复，不能仅因非原子写入就归类为 A。

### 保留为 A 类

1. Push 短命连接退避被无条件重置；
2. NOOP 超时检查发生在读取已到达帧之前；
3. ticket cache miss 无 single-flight，invalidate 无 generation 校验；
4. `start_workers` 先标记账号已启动，后启动子 worker，失败后不可重试；
5. worker/push task 无 JoinHandle 监督，panic 后账号仍被标记为已启动；
6. 登录准入的临时 `try_lock` 不保留，登录任务可能无限排队且排队时间不计入 timeout。

### 降为 C 类

1. heartbeat 重叠：可能发生，但尚无证据证明重复 heartbeat 本身错误；
2. Profile saved login 不回退：可能是有意优先官方文件，避免使用陈旧 daemon trust；
3. wake 绕过退避：wake 本身是主动调度机制，只在特定时序下绕过 error delay；
4. ClientCheck 精确匹配无持久化事件：是可观测性缺口，不是已证实的功能缺陷；
5. logout/renewal 事件可能缺失：其他持久化状态可以证明操作结果；
6. daemon.log 无轮转：长期运行风险存在，但尚无不可接受影响的证据。

### 降为 D 类

1. raw、skipped label、receipt 非原子写入，但已有幂等重放和 conflict 检查；
2. sync cursor 先推进，但 pending journal 能恢复投影；
3. `-13` 后只 renewal 一次、失败后 logout 并停止自动重连。

---

## 2. A 类缺陷复核矩阵

| 编号 | 缺陷 | 分类 | 触发条件 | 恢复机制 | 现有测试 | 修复批次 |
|---|---|---|---|---|---|---|
| A1 | Push 短命连接 1 秒重连 | A | ready 后立即断开并重复 | backoff 最终仍会增长，但每轮重置 | 未发现针对性测试 | 第二批 |
| A2 | NOOP 已到达回复未读取即超时 | A | NOOP 后 >15 秒未 poll/rpc，回复已在 socket buffer | 断线重连 | 有正常 timeout 测试，无 delayed-read 测试 | 第二批 |
| A3 | ticket 并发 handshake / 误清新 ticket | A | cache miss 并发，或旧请求失败晚于新 ticket 写入 | 下一请求重新 handshake | 未发现并发测试 | 第二批 |
| A4 | worker 启动标记不可重试 | A | clear_runtime 或 start_push_worker 失败 | 无，账号留在 workers set | 未发现 | 第二批 |
| A5 | worker/push panic 无监督 | A | task panic 或异常退出 | 无自动重启 | 未发现 | 第二批 |
| A6 | 登录排队不计 timeout | A | gate 被其他操作长期占用 | cancel 可终止等待 | 未发现 | 第二批 |
| C1 | heartbeat 重叠 | C | push catch-up 期间 polling tick | account lock/fence | 有 push ready 后不 polling 的注释和逻辑 | 先测试 |
| C2 | Profile saved login 不回退 | C | Profile saved login 缺失/损坏，daemon state 可用 | QR fallback | 有 QR fallback 分类测试 | 先确认设计 |
| C3 | wake 绕过 error backoff | C | tick 运行中收到 wake，tick 随后失败 | 下一轮重新退避 | 未发现 | 先测试 |
| C4 | ClientCheck 无持久化事件 | C | 精确匹配 | raw+receipt 保留 | 分类和 raw 测试 | 第一批功能 |
| D1 | raw/label/receipt 非原子 | D | 任一步崩溃 | 幂等重放、conflict check | 有 raw/receipt 测试 | 故障注入 |
| D2 | cursor 先推进 | D | staging 后崩溃 | pending journal replay | 有 staging rollback 测试 | 故障注入 |
| C5 | logout/event 非原子 | C | logout 后、event 前崩溃 | operation、logged-out、epoch | 未发现崩溃测试 | 第一批恢复 |
| C6 | renewal state/event 非原子 | C | state 保存后、event 前崩溃 | state 本身证明 renewal | 未发现崩溃测试 | 第一批恢复 |
| C7 | daemon.log 无轮转 | C | 长期运行、日志持续增长 | 无 | daemon log 读取测试 | 第一批功能 |

---

## 3. 每项缺陷证据与最小触发条件

### A1. Push 短连接重连退避

源码：

- `crates/wechat-core/src/push.rs:80-113`
- `start_push_worker`

关键代码：

```rust
let result = core.push_session(&account, &ready).await;
let was_ready = ready.swap(false, Ordering::AcqRel);
if was_ready {
    backoff = 1;
}
...
tokio::time::sleep(Duration::from_secs(backoff)).await;
backoff = (backoff * 2).min(60);
```

调用链：

```text
start_workers
→ start_push_worker
→ push_session
→ push_session_active
→ ready = true
→ 连接立即失败
→ was_ready = true
→ backoff = 1
→ sleep 1s
→ 重复 handshake / heartbeat / catch-up
```

最小触发：

- mock push session 每次都短暂 ready，随后立即返回错误；
- 重复至少 3 次；
- 观察 reconnect 间隔始终约 1 秒，而不是 1、2、4 秒。

当前行为：只要曾经 ready，不论 ready 持续多久，backoff 都重置。

预期行为：只有 session 健康持续达到最小阈值后才重置 backoff；短命 session 应继续退避，并加入 jitter 或 circuit breaker。

本地影响：

- 重复 handshake、heartbeat、catch-up sync；
- 增加 CPU、网络和 store event 压力；
- 可能放大其他连接问题。

恢复机制：单次失败后 backoff 会翻倍，但下一轮 ready 再次重置，因此短命循环下没有有效恢复。

现有测试：未发现 ready-then-immediate-disconnect 的退避测试。

Mock 测试：

1. 注入可控 push session，记录每次启动时间；
2. 每次 ready 后立即失败；
3. 使用虚拟时钟或可注入 sleep；
4. 断言间隔递增；
5. 再模拟 ready 持续超过健康阈值，断言 backoff 重置。

修复方案：

- 记录 session start 和 ready time；
- 只有 ready duration ≥ 健康阈值才重置；
- backoff 增加 jitter；
- 连续短命失败达到阈值后进入更长 circuit breaker；
- 不改变认证字段。

兼容性：只改变重连时序，不影响数据库和 Profile。回滚为恢复原 backoff 逻辑。

---

### A2. NOOP 回复读取与超时判断

源码：

- `crates/wechat-protocol/src/push.rs:13-16`
- `push.rs:240-286`
- `push.rs:334-345`
- `push.rs:469-497`

常量：

```rust
const KEEPALIVE_INTERVAL_MS: u64 = 30_000;
const KEEPALIVE_TIMEOUT_MS: u64 = 15_000;
```

超时判断：

```rust
ensure!(
    noop_sent_ms.is_none_or(|sent| now_ms.saturating_sub(sent) < KEEPALIVE_TIMEOUT_MS),
    "Native keepalive timed out"
);
```

`poll()` 先调用 `keepalive()`，再读取 socket：

```rust
pub(crate) async fn poll(...) {
    self.keepalive().await?;
    ...
    let packet = self.session.poll_application(remaining).await?;
    self.inbox.observe(&packet)?;
}
```

`rpc()` 同样先 `keepalive()`，后读取回复。

最小触发：

1. 发送 NOOP；
2. 服务器回复已进入本地 socket buffer；
3. 调用方因通知处理、短链请求或其他工作，超过 15 秒没有再次 poll/rpc；
4. 下一次 poll 先检查 timeout，直接失败；
5. 已到达的 NOOP reply 没有机会被 `Inbox::observe` 消费。

当前行为：把“回复已到达但未读取”误判为“服务器未回复”。

预期行为：声明 timeout 前，先非阻塞 drain 已到达帧；若其中包含 NOOP reply，应清除 `noop_sent_ms`。

恢复机制：断开并重连 push session，但会重复 handshake 和 catch-up。

现有测试：

- `push.rs:853-1030` 覆盖 interleaved notifications 和正常 keepalive timeout；
- 未覆盖 reply 已到达但读取延迟超过 timeout。

Mock 测试：

1. 使用可控 transport 和虚拟时钟；
2. 发送 NOOP；
3. 把 reply 放入 read queue；
4. 推进时钟 16 秒但不 poll；
5. 调用 poll；
6. 断言不超时，reply 被消费；
7. 再模拟无 reply，断言仍超时。

修复方案：

- 在 timeout 判断前 drain 已到达帧；
- 或引入 dedicated reader task，由 reader 持续消费 NOOP reply；
- 保持 frame limit 和通知合并语义；
- 不改变 NOOP 协议内容。

兼容性：只改变本地读取时序。回滚为恢复原 keepalive 检查顺序。

---

### A3. Ticket cache single-flight 与 generation

源码：

- `crates/wechat-protocol/src/account.rs:763-808`
- `account.rs:895-922`
- `crates/wechat-protocol/src/mmtls.rs:205-274`

Cache miss 路径：

```rust
if let Some(short) = short_link.get_at_ms(host, now_ms) {
    return Ok(short);
}
Self::async_new_short_session(...).await
```

`async_new_short_session` 直接 handshake，完成后 `put_issued` 覆盖 cache。

Cache 结构：

```rust
pub(crate) struct ShortLinkCache {
    entry: Mutex<Option<CachedShortLink>>,
}
```

没有：

- in-flight handshake 状态；
- single-flight future；
- generation；
- compare-and-clear invalidate。

失败路径：

```rust
.inspect_err(|_| {
    short_link.invalidate();
})?;
```

`invalidate()` 无条件清空当前 entry：

- `mmtls.rs:265-270`

最小触发一：并发 cache miss

1. cache 为空；
2. 两个请求同时调用 `async_short_session`；
3. 两者都 miss；
4. 两者都 handshake；
5. 后完成者覆盖先完成者。

最小触发二：旧请求误清新 ticket

1. 请求 A 使用旧 ticket；
2. 请求 B handshake 并写入新 ticket；
3. 请求 A 随后失败；
4. A 调用 `invalidate()`；
5. B 的新 ticket 被清空；
6. 下一请求再次 handshake。

当前行为：重复 handshake，且失败清理可能影响更新的 ticket。

预期行为：

- 同一 host 的 cache miss 只允许一个 handshake；
- 其他请求等待同一结果；
- invalidate 只清理失败请求实际使用的 ticket generation。

恢复机制：下一请求重新 handshake，功能可恢复，但增加连接次数。

现有测试：未发现并发 cache miss 或 stale invalidate 测试。

Mock 测试：

1. 可控 handshake transport，阻塞第一个 handshake；
2. 并发发起两个 short session 请求；
3. 断言 handshake 次数为 1；
4. 模拟旧请求失败晚于新 ticket 写入；
5. 断言新 ticket 不被清空；
6. 模拟 handshake 失败，断言等待者收到同一错误且可重试。

修复方案：

- cache 增加 generation；
- `get` 返回 `(generation, ShortSession)`；
- `invalidate(generation)` 只在 generation 匹配时清空；
- 增加 in-flight 状态和等待机制；
- 取消时不能让等待者永久阻塞；
- 不改变 ticket 协议内容。

兼容性：cache 只在内存中，不影响数据库。回滚为恢复原 cache。

---

### A4/A5. Worker 启动标记与监督

源码：

- `crates/wechat-core/src/runtime.rs:2440-2466`
- `start_workers`

关键顺序：

```rust
if !workers.insert(account.id.clone()) {
    continue;
}
store.clear_runtime(...)?;
store.clear_runtime(...)?;
start_push_worker(&account.id)?;
start_received_media_worker(&account.id);
spawn_account_worker(account.id);
```

问题一：账号先插入 `workers` set，后执行可能失败的初始化。若 `clear_runtime` 或 `start_push_worker` 失败，函数返回错误，但账号仍在 set 中。再次调用 `start_workers` 会直接 `continue`，无法重试。

问题二：

- `start_push_worker` 使用 `tokio::spawn`，不保存 JoinHandle：
  - `push.rs:80-113`
- `spawn_account_worker` 使用 `tokio::spawn`，不保存 JoinHandle：
  - `crates/wechat-core/src/worker_loop.rs:68-91`

task panic 或异常退出后：

- workers set 仍包含账号；
- push health 可能保留旧 ready flag；
- 无自动重启；
- 无结构化事件说明 worker 已停止。

最小触发：

1. 让 `clear_runtime` 或 `start_push_worker` 第一次失败；
2. 再次调用 `start_workers`；
3. 观察账号被跳过。

或：

1. 注入会 panic 的 worker tick；
2. 等待 task 结束；
3. 观察账号仍在 workers set 且无新 worker。

预期行为：

- 启动失败应回滚 workers set；
- task 结束应被监督；
- 非预期退出应记录事件并按退避重启；
- 正常 shutdown 不应重启。

恢复机制：进程重启后 workers set 重建；运行中无恢复。

现有测试：未发现启动失败重试或 worker panic 监督测试。

Mock 测试：

1. 注入 store failure；
2. 第一次 start 失败；
3. 修复 store；
4. 第二次 start 成功；
5. 注入 worker panic；
6. 断言监督器记录并重启；
7. shutdown 后断言不重启。

修复方案：

- 先完成可失败初始化，再插入 workers set；或失败时 remove；
- 保存 JoinHandle 或使用监督 task；
- 区分正常停止、账号删除、Core stopping 和 panic；
- 重启使用退避，避免 panic loop；
- 不改变账号数据。

兼容性：只改变任务生命周期。回滚需保留 workers set 语义，避免重复 worker。

---

### A6. 登录准入与在途请求

源码：

- `runtime.rs:1022-1118`
- `login_keyed`
- `runtime.rs:1137-1145`
- `login_worker`

准入代码：

```rust
let gate = self.gate(account)?;
if gate.try_lock().is_none() {
    bail!(codes::OPERATION_IN_PROGRESS);
}
```

`try_lock()` 返回的 guard 没有保存，语句结束后立即释放。随后 spawn 登录任务：

```rust
tokio::spawn(async move {
    let _guard = gate.lock().await;
    login_worker(...).await
});
```

`login_worker` 的 start 时间在获得 gate 后才开始：

- `runtime.rs:1145` 附近

timeout 检查：

- `runtime.rs:1314-1315`
- `runtime.rs:1348-1349`

最小触发：

1. 其他操作持有 account gate；
2. 在 gate 被占用前瞬间调用 login，`try_lock` 成功但 guard 立即释放；
3. 其他操作重新获得 gate 并长期持有；
4. 登录任务在 `gate.lock().await` 无限等待；
5. timeout 不包含排队时间；
6. operation 长时间停留在 starting。

另一时序：

1. gate 已被占用；
2. login 直接返回 `OPERATION_IN_PROGRESS`。

因此同一调用在不同时序下可能立即失败，也可能无限排队，行为不一致。

在途请求问题：

- account network permit 在网络 I/O 期间释放 account lock；
- 登录准入不等待所有旧 session 在途请求完成；
- fence 能阻止旧结果写回，但不能撤回已发送请求。

预期行为：

- 准入语义明确：要么立即失败，要么有界排队；
- timeout 从 operation 创建时开始；
- cancel 能终止排队；
- 登录安装前确认旧 session 请求已结束或已被 fence。

恢复机制：用户 cancel 可终止；gate 释放后登录继续。无自动 timeout 恢复。

现有测试：未发现 gate 竞态和排队 timeout 测试。

Mock 测试：

1. 持有 gate；
2. 调用 login；
3. 推进虚拟时钟超过 timeout；
4. 断言 operation expired 或明确排队状态；
5. cancel 排队登录；
6. 断言不发送 QR/manual auth；
7. 模拟旧 session 在途请求，断言登录安装等待或 fence 生效。

修复方案：

- 保存 try_lock guard 并传给登录任务，或使用有界 admission queue；
- operation deadline 从创建时计算；
- 排队等待支持 cancel 和 timeout；
- 明确 in-flight request drain 规则；
- 不改变认证字段。

兼容性：可能改变 login API 的失败时序；需保留 idempotency key 语义。回滚为恢复原准入逻辑。

---

## 4. 降级问题复核

### C1. Heartbeat 重叠

源码：

- `runtime.rs:2488-2655`
- `tick_session`
- `push.rs:122-196`

tick 在 housekeeping 后检查 `push_connected`。push ready 后不会发送 polling heartbeat，注释也明确说明该意图：

- `runtime.rs:2504-2507`
- `runtime.rs:2572-2575`

但 push catch-up 期间 ready=false，polling tick 可能发送 heartbeat；push 初始化也发送 initial heartbeat。account lock 在网络 I/O 时通过 permit transfer 释放，因此两者可能重叠。

尚无证据证明重复 heartbeat 会造成状态错误。先用 mock 记录 heartbeat 时间和 session fence，确认是否同 session、同 cursor 重复发送，再决定是否修复。

### C2. Profile saved login 回退

源码：

- `crates/wechat-core/src/official_profile.rs:159-192`
- `official_profile.rs:341-372`

`saved_device_source` 在 prefer profile files 时直接返回 Profile source；Profile saved login 缺失、损坏、logout-locked 或 cookie 过长时返回 `None`，不回退 daemon state。

这可能导致不必要 QR，但也可能是有意避免使用陈旧 daemon trust。需要先确认设计意图和 identity 一致性条件，不能直接归类为 A。

建议先补测试和诊断：

- Profile saved login 本地损坏；
- daemon state identity 一致；
- auto strategy 是否进入 QR；
- 事件中记录未回退原因，但不记录凭证。

### C3. Wake 退避

源码：

- `runtime.rs:2468-2478`
- `worker_loop.rs:68-91`
- `worker_loop.rs:143-168`

`Notify::notify_one` 在 tick 运行中调用时 permit 被保留。tick 失败后即使 delay 设置为 5–60 秒，下一轮 select 也会因 wake 立即运行。

但 wake 的设计目的就是让新工作立即运行。问题只在于 error backoff 没有最低等待时间。应先测试 wake 来源和失败类型，再决定是否区分普通 wake 与 error deadline。

### C4. ClientCheck 精确匹配事件留存

源码：

- `crates/wechat-core/src/sync_commands.rs:209-219`
- `crates/wechat-core/src/system_control.rs:216-226`

精确匹配保存 raw 和 receipt，增加内存计数，但不保存 skipped label 或 account event。形状不匹配才保存 skipped label。

这是可观测性缺口，不是已证实功能缺陷。第一批可增加结构化事件，但不得记录 ReportContext 原文，也不得与后续 `-13` 建立因果关系。

### D1. Raw、label、receipt 恢复

源码：

- `crates/wechat-core/src/sync_projection.rs:436-456`
- `sync_projection.rs:517-548`
- `runtime.rs:2175-2202`

非原子写入已有恢复：

- raw 已存、receipt 未存：重放时 conflict check 后继续；
- label 已存、receipt 未存：重放幂等覆盖；
- receipt 已存、finish_sync 未完成：重放跳过 command，再 finish；
- raw 内容冲突：明确报错，不覆盖。

因此不因非原子自动归类 A。第三批先做故障注入，确认每个崩溃窗口都能恢复。

### D2. Cursor 与 pending projection

源码：

- `crates/wechat-store/src/operations.rs:762-820`
- `runtime.rs:2124-2225`

batch、received-cursor、origin 在同一 transaction 中写入。cursor 表示命令已可靠暂存，不表示 profile 投影完成。pending journal 可在重启后 replay，receipt 防止重复投影。

这是明确设计取舍，未发现缺陷。

### C5/C6. Logout、renewal 与 event

源码：

- `crates/wechat-core/src/session_auth.rs:257-446`
- `crates/wechat-store/src/operations.rs:532-541`

renewal 先保存 state，再写 renewed event。logout 先完成本地登出，再写 auth_required event。崩溃可能造成事件缺失，但 state、operation、logged-out、logout-epoch 可以证明结果。

因此不是已证实功能缺陷。第一批可增加启动恢复或事件补写，但必须避免重复事件。

### C7. daemon.log 轮转

源码：

- `crates/wx/src/daemon.rs:294-299,434,463,554`

日志以 append 打开，未发现轮转。长期运行可能增长，但尚无日志量、磁盘影响或不可接受运行后果的证据。

轮转设计必须注意：daemon 进程持有 stdout/stderr fd，单纯 rename 文件不会让进程写入新文件。需要进程内日志 writer、 reopen 机制或外部 copytruncate 策略，并测试权限和丢失窗口。

---

## 5. 第一批修复：诊断和日志

目标是提高可追溯性，不改变协议字段，不建立未经证明的因果关系。

### 5.1 ClientCheck 结构化事件

设计：

- 精确匹配和形状不匹配都写结构化事件；
- 字段只包含：
  - account；
  - classification；
  - exact_match；
  - batch_id；
  - command_index；
  - receipt；
  - received_at 或 batch created_at；
  - origin；
- 不记录 ReportContext、Basic、Cellular 原文；
- 不记录 raw payload；
- 使用 append_event_once，key 由 receipt 派生，避免重放重复事件。

测试：

1. 精确匹配只写一条事件；
2. 重放不重复；
3. 形状不匹配事件含 systemKind；
4. 事件不含敏感字段；
5. retention 后行为明确。

预计文件：

- `crates/wechat-core/src/sync_commands.rs`
- `crates/wechat-core/src/sync_projection.rs`
- `crates/wechat-core/src/event_payloads.rs`
- 相关测试文件

数据库兼容：新增 event kind 或复用 diagnostic event；旧版本读取新事件时需能忽略未知 kind。回滚后新事件保留在 store 中，不影响账号状态。

### 5.2 只读诊断摘要

设计输出：

- 最近认证时间和方式；
- 最近 session 拒绝 source/service code；
- 最近 renewal outcome/service code；
- 最近 logout/auth_required；
- ClientCheck 命中次数和最近时间；
- pending/blocked sync batch 数；
- cursor projection 是否 pending；
- scheduled renewal 是否启用；
- computer name 是否为默认值；
- device type/client version 是否为当前固定 profile。

禁止输出：

- session key；
- auto_auth_key；
- cookie；
- API token；
- 私钥；
- 完整 raw payload；
- 未脱敏 ClientCheck 内容。

测试：

1. 合成 store 数据；
2. 断言摘要字段正确；
3. 断言敏感字段不出现；
4. event trim 后摘要明确显示证据缺失；
5. 多账号隔离。

预计文件：

- `crates/wechat-core/src/event_payloads.rs`
- `crates/wechat-store/src/storage_usage.rs`
- CLI/API 对应文件
- 文档

数据库兼容：只读聚合不改变 schema。回滚为移除命令或隐藏字段。

### 5.3 daemon.log 轮转

设计前先测量：

- 正常运行日志速率；
- scheduled renewal、worker failure、push reconnect 的日志量；
- systemd/Docker/Desktop 是否已有外部轮转。

候选方案：

1. daemon 启动时检查大小，超过阈值则轮转旧文件；
2. 进程内 writer 按大小轮转；
3. 保留固定数量和总容量；
4. 保持 0600 权限和 NOFOLLOW 安全检查。

测试：

1. 超过阈值后轮转；
2. 轮转不丢失当前进程输出；
3. 权限保持私有；
4. symlink 攻击被拒绝；
5. 旧日志按保留策略清理。

预计文件：

- `crates/wx/src/daemon.rs`
- 配置和文档

数据库兼容：不影响账号数据库。回滚为停用轮转，保留已轮转文件。

### 5.4 Logout / renewal 事件恢复

设计：

- 启动时检查 logged-out、logout operation 与最近 auth_required event 是否一致；
- 若登出已生效但事件缺失，补写一条 recovery event，并标记 recovered；
- renewal state 已更新但 renewed event 缺失时，只在能可靠证明时补写；
- 使用 append_event_once 防止重复。

测试：

1. 在 logout 后、event 前注入崩溃；
2. 重启后补写一次；
3. 再次重启不重复；
4. renewal state/event 不一致时不伪造 service code。

预计文件：

- `crates/wechat-core/src/session_auth.rs`
- `crates/wechat-core/src/runtime.rs`
- `crates/wechat-store/src/event_receipts.rs`

数据库兼容：新增 recovery event，不修改账号状态。回滚后补写事件保留。

### 5.5 README 和首次登录风险提示

设计：

- README、README.zh-CN 顶部警告；
- Desktop 首次登录和 CLI login 前提示；
- 明确多用户同步限制报告；
- 明确不建议主力或重要账号；
- 明确已限制时停止自动重连和反复扫码；
- 不承诺改名或稳定性补丁能消除风险。

测试：文档检查和 UI snapshot。

预计文件：

- `README.md`
- `README.zh-CN.md`
- Desktop/CLI 登录界面文件
- 安装文档

回滚：恢复文案，不影响数据。

---

## 6. 第二批修复：连接稳定性

每项独立提交、独立回归测试，不改变认证设备字段和协议身份参数。

### 6.1 Push backoff

- 记录 ready duration；
- 短命 session 不重置 backoff；
- jitter；
- circuit breaker；
- cancel/shutdown 立即退出 sleep。

测试：A1 mock 场景。

### 6.2 NOOP drain

- timeout 前 drain 已到达帧；
- 或 dedicated reader；
- 保持通知合并和 frame limit；
- 取消时不丢失已到达通知。

测试：A2 delayed-read 场景。

### 6.3 Ticket single-flight

- generation；
- in-flight handshake；
- compare-and-clear invalidate；
- handshake 失败唤醒等待者；
- cancel 不阻塞其他等待者。

测试：A3 并发和 stale invalidate 场景。

### 6.4 Worker 监督

- 启动失败回滚 workers set；
- JoinHandle 监督；
- panic 事件和退避重启；
- shutdown 不重启；
- 账号删除后不重启。

测试：A4/A5 场景。

### 6.5 登录准入

- 明确立即失败或有界排队；
- deadline 包含排队；
- cancel 终止排队；
- in-flight request drain/fence；
- idempotency key 保持一致。

测试：A6 场景。

### 6.6 先验证再修复

- heartbeat 重叠；
- wake 退避；
- Profile saved login 回退。

先补 mock 测试和诊断，确认实际行为不符合预期后再改。

数据库兼容：第二批主要改变内存状态和任务时序，不改变 schema。回滚为逐项 revert；需注意 worker 监督回滚不能留下重复 worker。

---

## 7. 第三批修复：持久化一致性

先做故障注入，不直接重构 transaction。

### 7.1 Raw / label / receipt

故障点：

1. raw 写入前；
2. raw 后、label 前；
3. label 后、receipt 前；
4. receipt 后、finish_sync 前；
5. finish_sync 后。

验证：

- 重启后 batch 能完成；
- command 不重复产生副作用；
- raw conflict 被检测；
- skipped label 与 raw 成对保留；
- cursor 不丢失。

### 7.2 Sync cursor / pending projection

故障点：

1. batch staging transaction 前；
2. staging 后、projection 前；
3. 单 command receipt 后；
4. finish_sync 前；
5. profile checkpoint 前。

验证：

- pending journal replay；
- receipt 跳过；
- blocked batch 可重试；
- cursor 不回退；
- 消息不重复写入 Profile。

### 7.3 Renewal state / event

故障点：

1. renewal 请求发送前；
2. 服务器接受后、state 保存前；
3. state 保存后、event 前；
4. event 后、schedule 更新前。

验证：

- 不重复 renewal；
- state 与 schedule 一致；
- event 缺失可恢复或明确标记；
- 不伪造 outcome/service code。

### 7.4 Logout epoch / logged-out / operation / event

故障点：

1. disconnect 后；
2. begin_logout 后；
3. finish_logout 后；
4. auth_required event 前。

验证：

- 重启后不自动重连；
- 旧 session 请求被 fence；
- logout operation 状态正确；
- event 不重复；
- 显式重新登录仍可进行。

只有故障注入证明现有恢复不可靠时，才扩大 transaction 范围。否则保留现有幂等机制。

数据库兼容：若新增 recovery marker 或 event kind，需保证旧版本可读。回滚时不能删除已写入的 receipt、epoch 或 operation。

---

## 8. 数据库兼容性与回滚

### 第一批

- 新增事件和诊断摘要：向后兼容；
- daemon.log 轮转：不影响数据库；
- README/UI 提示：无数据影响；
- 回滚：停用新事件写入和轮转，保留已生成记录。

### 第二批

- push、NOOP、ticket、worker、login admission：主要内存和时序变化；
- 不迁移 Profile、vault、账号状态；
- 回滚：逐项 revert，重启 daemon 后恢复旧行为；
- 风险：回滚 worker 监督时需避免重复 worker。

### 第三批

- 先故障注入，后决定是否改 transaction；
- 若新增 marker，必须设计旧版本读取和 retention；
- 不删除、覆盖或迁移现有 Profile、vault、历史数据库；
- 回滚不能删除 receipt、logout epoch 或 operation。

---

## 9. 预计修改文件清单

第一批：

- `README.md`
- `README.zh-CN.md`
- `crates/wechat-core/src/sync_commands.rs`
- `crates/wechat-core/src/sync_projection.rs`
- `crates/wechat-core/src/event_payloads.rs`
- `crates/wechat-core/src/session_auth.rs`
- `crates/wechat-store/src/storage_usage.rs`
- `crates/wechat-store/src/event_receipts.rs`
- `crates/wx/src/daemon.rs`
- CLI/API 诊断相关文件
- 对应测试文件

第二批：

- `crates/wechat-core/src/push.rs`
- `crates/wechat-protocol/src/push.rs`
- `crates/wechat-protocol/src/account.rs`
- `crates/wechat-protocol/src/mmtls.rs`
- `crates/wechat-core/src/runtime.rs`
- `crates/wechat-core/src/worker_loop.rs`
- 对应测试文件

第三批：

- `crates/wechat-core/src/sync_projection.rs`
- `crates/wechat-core/src/session_auth.rs`
- `crates/wechat-store/src/operations.rs`
- `crates/wechat-store/src/event_receipts.rs`
- `crates/wechat-store/src/retention.rs`
- 故障注入测试文件

严格不修改：

- device_type；
- client_version；
- device_id 生成格式；
- manual auth / auto auth 未知字段；
- ClientCheckGetExtInfo 应答内容；
- 任何冒充官方客户端或绕过服务器风控的身份、特征或载荷。

---

## 10. 进入第一批代码修改前的确认点

1. ClientCheck 事件字段和 retention；
2. 诊断摘要的 CLI/API 形式；
3. daemon.log 轮转阈值、保留数量和部署方式；
4. logout/renewal recovery event 的标记方式；
5. README 警告文案；
6. 第一批是否只做诊断和日志，不触碰连接稳定性。

上述内容明确后，再进入第一批代码修改。
