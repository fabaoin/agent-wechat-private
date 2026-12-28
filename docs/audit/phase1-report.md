已完成只读源码分析。分析对象为 [thisnick/agent-wechat](https://github.com/thisnick/agent-wechat) 提交 `06ecc2f2def6cee634e3f5df248ac4eb4d7bfb31`。未修改代码、未运行项目、未操作真实微信账号。

下文 `crates/` 指 `packages/native-client-rust/crates/`。

## 结论先行

项目整体的登录状态管理并不粗糙，已经具备加密状态保存、投影 journal、会话代际栅栏、CAS、单次 renewal、登录幂等和 Profile lease 等机制。没有发现“worker 每轮重新登录”或“普通网络超时就自动扫码登录”的代码。

目前最值得优先处理的是以下本地稳定性问题：

1. **Push 连接只要曾经 ready，断开后退避就重置为 1 秒。** 如果连接反复完成初始化后迅速断开，会形成约每秒一次的重连，并重复 heartbeat 和多类同步。
2. **NOOP keepalive 回复可能已经到达，但因长时间未被读取而被误判超时。** 这会造成不必要的断线、重新 handshake 和 catch-up。
3. **短连接 ticket cache miss 没有 single-flight。** 多个并发请求可能同时进行 MMTLS handshake；任意 exchange 错误还会无条件清除 ticket cache。
4. **Push 初始化期间，长连接 heartbeat 与短连接 polling heartbeat 可能重叠。**
5. **登录准入没有保留账号锁，也没有等待旧会话在途请求。** 登录认证可能与旧请求重叠，登录任务还可能无期限排队。
6. **官方 Profile saved login 读取失败时不回退 daemon 状态。** 即使 daemon 中仍有可用的 `auto_auth_key`，也可能直接进入 QR 登录。
7. **单写入者保证只覆盖同一数据目录和同一 Profile 路径。** 官方客户端、复制的 Profile/凭证、另一台机器或容器中的同一账号不受本地锁协调。

这些问题只能证明会增加重复认证、重复连接、重复请求或状态不一致的概率。源码不能证明它们与账号限制之间存在确定的因果关系，也不能推导任何风控阈值。

## 1. 登录与设备信任机制

### 凭证来源与保存

登录状态主要分三层：

- daemon vault 加密保存的完整 `AccountState`；
- 官方 Profile `global_config` MMKV 中的 saved-device 信任材料；
- `key_info.db` 与 legacy `key_info.dat` 中的 `key_info`。

`AccountState` 保存设备、UIN、用户名、cookie、session/request/response key、`auto_auth_key`、`key_info`、数据库密码、认证响应快照和连接 host：

- `crates/wechat-protocol/src/client.rs:128-199`，`AccountState`、`validate`
- `crates/wechat-protocol/src/client.rs:1052-1149`，`reduce_auth`

已证实：

- `auto_auth_key`、`key_info` 和数据库密码来自服务器认证响应，不是本地任意生成的长期凭证。
- session/request/response key 由临时 ECDH 与认证响应派生。
- QR/saved-device 批准后的 manual auth 每次生成临时 P-224 ECDH。
- saved-device push 每次生成临时 RSA 公钥，但复用既有 `auto_auth_key`。
- 已有状态更新时，用户名或 UIN 变化会被拒绝。

登录成功后先把 `AccountState` 加密提交到 daemon，再投影到官方 Profile：

- `crates/wechat-core/src/runtime.rs:850-880`，`install_login_operation`
- `crates/wechat-core/src/runtime.rs:804-841`，`save_state`、`persist_state`
- `crates/wechat-core/src/native_account.rs:18-72`，`PersistAccount::persist`

Profile 投影不是直接写文件，而是先保存加密 journal，再依次发布 `key_info`、MMKV、routing，最后回读校验：

- `crates/wechat-core/src/saved_login.rs:195-297`，`publish_saved_login_journal`
- `crates/wechat-core/src/saved_login.rs:364-409`，`project_saved_login_inner`
- `crates/wechat-profile/src/login_storage.rs:537-638`，`publish_saved_key_info_guarded`

投影带有 credential generation、logout epoch、identity binding 和文件变化检查，设计上能避免旧代际覆盖新状态。

### 设备身份与 Profile

Profile identity 包含用户名、UIN 和 device ID。完整 device ID 可为 16–256 字节，但请求只使用前 16 字节：

- `crates/wechat-profile/src/mmkv.rs:11-24`，`ProfileIdentity`、`request_device_id`
- `crates/wechat-profile/src/mmkv.rs:58-148`，`read_mmkv_identity`

`AccountState.device.device_id` 必须恰好为 16 字节，并与 Profile identity 前 16 字节比较：

- `crates/wechat-protocol/src/client.rs:55-91`，`DeviceProfile`
- `crates/wechat-core/src/identity.rs:320-431`，`check_state_profile_with`

新设备 ID 由随机字节十六进制编码、加前缀后截断为 16 字节，实际保留约 15 个十六进制字符的随机部分：

- `crates/wechat-protocol/src/client.rs:70-79`，`DeviceProfile::generate`

这不是已证实的账号风险。更重要的是设备身份必须稳定复用。当前 QR 路径会保存 device record；若保存的 device 与 Profile identity 不一致，会直接以 `ACCOUNT_DEVICE_MISMATCH` 失败，不会自动生成新设备：

- `crates/wechat-core/src/runtime.rs:1258-1284`

这能避免无意更换设备，但 Profile 被替换或 device record 过期时会形成硬失败，需要更好的无秘密诊断信息。

### 状态恢复顺序

`LoginStrategy::Auto` 的恢复顺序是：

1. 用既有 session 发送 heartbeat；
2. heartbeat 成功则直接恢复；
3. heartbeat 明确 session-rejected 时尝试一次 renewal；
4. renewal 仍被拒绝时尝试 saved-device；
5. saved trust 被特定错误拒绝时才回退 QR；
6. 非认证类 heartbeat 错误直接失败，不回退 QR。

证据：

- `crates/wechat-core/src/runtime.rs:1153-1199`，`login_worker`
- `crates/wechat-core/src/runtime.rs:1200-1257`

这个顺序是合理的：临时网络故障不会被误判为需要重新扫码。

### QR 与 saved-device 的区别

两者最终都进入“手机批准后 manual auth”流程，区别主要在挑战发起方式：

- QR：创建 QR challenge，不需要既有 `auto_auth_key`；有既有 `key_info` 时会携带。
- saved-device：使用既有 `auto_auth_key` 发起 push login，不生成 QR 图片。
- 两者都使用相同 poll 接口，批准后都调用 manual auth，并恢复 attempt 中保存的 `key_info`。

证据：

- `crates/wechat-protocol/src/client.rs:606-665`，`start_profile_qr_login_with_cert`
- `crates/wechat-protocol/src/client.rs:711-793`，`start_saved_login_async`
- `crates/wechat-protocol/src/client.rs:854-999`，poll 与 `complete_login_async`
- `crates/wechat-protocol/src/client.rs:1334-1359`，共同保留 `key_info` 的测试

QR attempt 本地名义过期时间为 240 秒，所有登录 attempt 都有 900 秒硬期限。未扫码 QR 默认最多刷新 3 次，即最多创建初始 QR 加 3 个替代 QR。Poll 间隔为 2 秒：

- `crates/wechat-protocol/src/client.rs:410-422`，`locally_expired`
- `crates/wechat-core/src/runtime.rs:351-405`，`QrRefresh`
- `crates/wechat-core/src/runtime.rs:1310-1429`，登录 poll 循环

### 登录失败处理

总体偏向“不自动重复提交认证”：

- saved-device 只有 session-rejected 或特定 saved-device 拒绝码才回退 QR；
- 其他 saved-device 发起错误直接失败；
- poll 只重试传输类错误，并保留同一 challenge；
- manual auth、auto auth 和 LAN upload 没有普通自动重试；
- 未知 poll 状态被映射为 Rejected，不再换一种方式继续尝试。

证据：

- `crates/wechat-core/src/runtime.rs:469-477`，`saved_trust_rejected`
- `crates/wechat-protocol/src/client.rs:509-548`，`is_retryable_login_poll_error`
- `crates/wechat-core/src/runtime.rs:1350-1378`

但 prelogin 层存在有界重发：特定服务响应可触发一次 cert switch 或 redirect，manual/auto auth 的同一请求可能被发送多次：

- `crates/wechat-protocol/src/prelogin.rs:73-92`，`PreloginPolicy`
- `crates/wechat-protocol/src/prelogin.rs:278-367`，`execute_exchange`

它不是无条件重试，但服务器对重复提交的幂等性无法由本仓库证明。

### 已证实的登录状态问题

**Profile saved login 不回退 daemon 状态。**  
选择 official Profile 且没有 pending 投影时，`saved_device_source` 只尝试 Profile 文件。Profile saved login 缺失、损坏、logout-locked 或 cookie 超过 15 字节时返回 `None`，即使 daemon `AccountState.auto_auth_key` 仍存在，也不会尝试：

- `crates/wechat-core/src/official_profile.rs:159-192`，`saved_device_source`
- `crates/wechat-core/src/official_profile.rs:341-372`，`official_saved_login`

结果是 Auto 策略可能直接进入 QR，增加重新批准次数。

**空长期凭证可能进入已接受状态。**  
`AccountState::validate` 不要求 `auto_auth_key`、`key_info` 非空，数据库密码也可为空；认证响应缺少字段时，`reduce_auth` 会把前两者设为空。后续 saved-login 投影或 managed Profile 创建才失败：

- `crates/wechat-protocol/src/client.rs:167-199`
- `crates/wechat-protocol/src/client.rs:1129-1144`

多处投影调用还忽略错误：

- `crates/wechat-core/src/runtime.rs:814,835,878`
- `crates/wechat-core/src/session_auth.rs:123,152`

因此可能出现“当前已登录，但 saved trust 不完整或 Profile 仍是旧代际”的状态。

**已接受但未安装的状态会丢失。**  
manual auth 已被服务器接受后，如果用户取消或本地安装失败，状态不会被 journal 化，下一次只能重新登录：

- `crates/wechat-core/src/runtime.rs:1379-1404`
- `crates/wechat-core/src/runtime.rs:850-880`

**manual auth attempt 没有单次提交栅栏。**  
core 当前不会自动重试 complete，但 protocol 公共 API 若对同一 attempt 再次调用 `complete_login_async`，源码没有 submitted/uncertain 状态阻止重复提交：

- `crates/wechat-protocol/src/client.rs:949-999`

## 2. 网络与连接稳定性

### 三类心跳

项目同时存在：

1. 长连接业务 heartbeat；
2. 长连接 NOOP keepalive；
3. push 不可用时的短连接 polling heartbeat。

长连接业务 heartbeat 在 push session 建立后立即发送，下一次间隔来自服务端 `next_interval`，本地限制为 30–180 秒：

- `crates/wechat-core/src/push.rs:9-11`，`heartbeat_interval`
- `crates/wechat-core/src/push.rs:122-196`，`push_session_active`
- `crates/wechat-protocol/src/push.rs:401-413`，`heartbeat_guarded`

NOOP keepalive 每 30 秒发送一次，15 秒未观察到回复则判定超时：

- `crates/wechat-protocol/src/push.rs:12-16`
- `crates/wechat-protocol/src/push.rs:276-286`，`should_send_keepalive`
- `crates/wechat-protocol/src/push.rs:334-345`，`keepalive`

关键问题是：`keepalive()` 在读取 socket 之前先做超时判定。如果通知处理或短连接 drain 超过 15 秒，即使 NOOP 回复已经到达本机缓冲区，下一次 poll/RPC 仍会先报 keepalive timeout。这会主动断开并重连。

Polling heartbeat 与长连接 heartbeat 使用同一业务 CGI，但走短连接，间隔被限制为 5–30 秒：

- `crates/wechat-protocol/src/account_operations.rs:12-24`，`NativeClient::heartbeat`
- `crates/wechat-core/src/runtime.rs:2643-2649`

Push 在完成初始 heartbeat、catch-up 和其他 drain 前 `ready=false`。Worker 只检查 ready，不检查 connecting/catching-up，因此这段时间 polling heartbeat 仍可能运行，长、短 heartbeat 可能重叠：

- `crates/wechat-core/src/push.rs:122-196`
- `crates/wechat-core/src/runtime.rs:2498-2596`，`tick_session`

### 断线重连

Push 连续失败且从未 ready 时，退避为：

`1, 2, 4, 8, 16, 32, 60, 60...` 秒。

但只要会话曾经 ready，断开后就重置为 1 秒：

- `crates/wechat-core/src/push.rs:80-113`，`start_push_worker`

如果服务端或网络反复让连接完成初始化后迅速断开，就会持续约每秒重连。每次重连还会重新执行长连接 handshake、初始 heartbeat、message sync、OpenIM/contact/clawbot 初始化：

- `crates/wechat-core/src/push.rs:122-196`

Worker 失败退避为 `(delay * 2).clamp(5, 60)` 秒，同样没有最大次数和 jitter：

- `crates/wechat-core/src/worker_loop.rs:141-170`

此外，worker wake 信号可以绕过错误退避。Tick 内排入 wake 后即使 heartbeat 失败，已保留的 wake permit 仍可能让下一 pass 立即运行：

- `crates/wechat-core/src/worker_loop.rs:77-88`
- `crates/wechat-core/src/runtime.rs:2468-2479`，`wake_account`

### 超时、重试与 ticket

普通 RPC 默认 timeout 为 30 秒，可配置上限为 120 秒：

- `crates/wechat-protocol/src/client.rs:473-488`
- `crates/wechat-protocol/src/client.rs:551-562`

单次短连接 exchange 在传输层不自动重发，避免“请求可能已到达服务器却再次提交”。这是正确的保守设计。

但短连接 ticket 存在两个竞态：

1. Cache miss 时没有 single-flight，多个并发请求可能同时 handshake；
2. 任意 exchange 错误都无条件 `invalidate()`，旧请求迟到失败可能清掉新请求刚写入的 ticket。

证据：

- `crates/wechat-protocol/src/account.rs:763-808`，`async_short_session`
- `crates/wechat-protocol/src/account.rs:895-922`
- `crates/wechat-protocol/src/mmtls.rs:206-274`，`ShortLinkCache`

Push 长连接 handshake 已经取得 short ticket，但没有写入账号的 `ShortLinkCache`。因此 cache 为空时，短连接请求仍可能额外建立一次只为取 ticket 的 long-link handshake：

- `crates/wechat-protocol/src/mmtls.rs:590-601,780-797`
- `crates/wechat-protocol/src/account_push.rs:25-57`

### 临时故障与认证失效区分

认证失效主要依据类型化 `ServiceRejected` 的 `-13`，不是超时、断线或错误字符串：

- `crates/wechat-protocol/src/errors.rs:156-225`，`is_session_rejected`
- `crates/wechat-core/src/session_auth.rs:38-41`，`authentication_required`

收到明确 `-13` 后，同一被拒 session 最多 renewal 一次。Renewal 成功时原请求不直接重放，而是返回 `SESSION_SUPERSEDED`；renewal 被拒时本地 logout，但保留凭证、Profile 和历史：

- `crates/wechat-core/src/session_auth.rs:187-446`
- `crates/wechat-core/src/session_auth.rs:334-359`，`logout_local`

同一种请求在 renewal 后的新 session 上再次被拒、且尚未成功过时，不会再次 renewal，避免两个服务轮流续期：

- `crates/wechat-core/src/session_auth.rs:14-27`
- `crates/wechat-core/src/session_renewal_tests.rs:113-231`

但 renewed session 的 unproven source 只保存在内存中。进程重启后，该防循环记录丢失，可能再 renewal 一次。

定时 renewal 默认每 24 小时一次，失败后从 10 分钟退避到最多 6 小时；但配置下限为 5 分钟：

- `crates/wechat-core/src/session_renewal.rs:13-24`
- `crates/wechat-core/src/session_renewal.rs:271-365`

默认配置没有频繁续期问题；若运维主动设为 5 分钟，则属于配置风险。

除 `-13` 外，DNS、TCP、HTTP、MMTLS、协议解码、本地 store、Profile、keepalive timeout 等错误大多统一归为 `connection_unavailable` 并无限重试。永久性本地或协议错误也会每 60 秒完整重连一次，没有熔断或 `Retry-After` 处理。

### 服务重启恢复

正常重启顺序通常是：

```text
短连接 polling heartbeat
→ 验证当前进程 generation
→ push long-link handshake
→ 长连接初始 heartbeat
→ catch-up sync
→ ready
```

证据：

- `crates/wechat-core/src/runtime.rs:2438-2466`，`start_workers`
- `crates/wechat-core/src/push.rs:19-29`，`push_allowed`
- `crates/wechat-core/src/runtime.rs:2584-2594`

这避免了重启后未经验证就直接建立 push。缺点是 backoff、ticket 和 renewed-session 防循环状态都在内存中；外部 supervisor 频繁重启时，每次都会重新 heartbeat，并可能重新 handshake 和 catch-up。

## 3. 异常行为与并发风险

### 登录准入与在途请求

登录准入代码只检查账号锁瞬间是否空闲，`try_lock()` guard 随即释放；spawn 的登录任务随后无期限等待 `gate.lock().await`，登录超时也从取得锁后才开始计算：

- `crates/wechat-core/src/runtime.rs:1059-1062`
- `crates/wechat-core/src/runtime.rs:1101-1118`
- `crates/wechat-core/src/runtime.rs:1137-1148`

同一 Core 内第二个登录仍会被活动表阻止，所以这不是两个登录 worker 并行的直接证据；问题是排队、取消和状态不一致。

更重要的是，账号网络请求会释放写锁，登录准入又不检查在途 session requests：

- `crates/wechat-core/src/account_network.rs:15-25`，`AccountNetworkPermit::transfer`
- `crates/wechat-core/src/session_auth.rs:187-225`，`fenced_request`
- `crates/wechat-core/src/runtime.rs:1029-1119`，`login_keyed`

旧请求已经发出但正在等待网络时，登录可以开始 heartbeat、renewal、saved-device 或 QR 认证。Session fence 能阻止旧结果写回本地，但不能撤回已经到达服务器的请求。

### 多进程与单写入者

已有三层保护：

- 同一数据目录的跨进程 `owner.lock`；
- 同一 canonical Profile 路径的 file lease；
- 同一 Core 内的账号异步写锁。

证据：

- `crates/wechat-store/src/lib.rs:199-249`
- `crates/wechat-store/src/lib.rs:433-437`
- `crates/wechat-core/src/account_lock.rs:40-96`

但保证范围有限：

- 官方客户端不遵守该锁；
- lease 键是 Profile 路径 hash，不是微信账号身份；
- 复制 Profile/凭证、另一台机器、另一容器不受协调；
- 不同 mount namespace 或临时目录可能看不到同一把锁；
- Profile 接管时的一次 `/proc/*/fd` 检查不能保证长期独占。

证据：

- `crates/wechat-core/src/official_profile.rs:96-152`，`reject_open_profile`
- `crates/wechat-store/src/lib.rs:213-249`

此外，`write_options` 在验证 identity 后直接设置 `exclusive_ownership_confirmed: true`，没有复核当前 Core 是否仍持有 lease：

- `crates/wechat-core/src/identity.rs:106-144`

正常启动路径会先取得 lease，因此这不等于当前必然双写；但 lease 是启动期约定，不是每次写入前的强制条件。

### Worker 监督缺失

`start_workers` 先把账号插入 `workers` set，再启动子 worker。任一步失败后账号仍被标记为已启动，再次调用不会补启动：

- `crates/wechat-core/src/runtime.rs:2440-2466`

Worker/push task 使用 `tokio::spawn` 后不保存或监控 `JoinHandle`。Task panic 或异常退出后没有监督重启，账号可能停止 heartbeat/sync，却没有明确告警：

- `crates/wechat-core/src/worker_loop.rs:68-91`
- `crates/wechat-core/src/push.rs:80-115`

这种状态不一致可能诱使用户反复登录、重启 hub 或启动另一个实例。

### 客户端登录竞态

Client UI 多窗口登录没有跨窗口锁。两个窗口可能生成不同 idempotency key、覆盖彼此的 operationId，或清除对方刚保存的 pending key：

- `packages/client-ui/src/login-attempt.ts:56-88`
- `packages/client-ui/src/login-attempt.ts:109-139`

同一 hub 的活动表通常会拒绝第二个登录，因此主要风险是状态展示和幂等恢复不一致，而不是两个认证 worker 并行。

CLI 默认每次生成新的登录 idempotency key。响应丢失后以默认参数重试，会形成新的登录尝试，而不是恢复原 operation：

- `crates/wx/src/login.rs:222-271`
- `crates/wechat-core/src/runtime.rs:1047-1058`

## 4. 已证实、可能影响与无法证实

### 已由源码证实

- Auto 登录顺序为 heartbeat → renewal → saved-device → QR，非认证错误不回退 QR。
- QR 与 saved-device 最终都走 manual auth。
- Poll 只重试传输错误；普通短连接 RPC 不在传输层自动重发。
- `-13` 后同一 session 最多 renewal 一次，同类请求重复被拒不会无限 renewal。
- Push ready 后断开，退避重置为 1 秒。
- NOOP 超时判定发生在读取已到达回复之前。
- Push 初始化期间 polling heartbeat 可能与长连接 heartbeat 重叠。
- Ticket cache miss 没有 single-flight，invalidate 没有 generation 校验。
- 登录准入不保留账号锁，也不等待在途 session requests。
- Profile saved login 失败时不回退 daemon state。
- 单写入者锁不覆盖官方客户端、复制凭证和跨机器运行。

### 可能影响账号稳定性

- 短命 push 连接造成高频重连和重复初始化同步。
- NOOP 误判造成不必要的断线和重新 handshake。
- Ticket 竞态造成额外 long-link handshake。
- 长、短 heartbeat 重叠增加认证类请求数量。
- 登录与旧请求重叠造成 session superseded 和重复提交不确定性。
- Profile saved trust 损坏时不必要地进入 QR。
- 投影 pending 期间 daemon 与 Profile 代际不一致，不同重启可能走不同 saved source。
- Worker 异常退出后用户反复登录或重启。
- 多账号退避没有 jitter，网络恢复时可能同步重连。

### 无法由源码证实

- 微信服务器如何判定设备信任、saved trust 何时过期。
- 重复 QR、poll、renewal、heartbeat 或重连是否会触发限制。
- `-13`、`-2017` 在所有场景下的确切服务器原因。
- logout 是否撤销 saved-device 信任；源码明确标记为 `unverified`。
- managed Profile 是否能被同版本官方客户端完整接受；源码明确标记 `officialStartupVerified: false`。
- 官方客户端在相同网络故障下的精确重连时序。

## 5. 改进建议与优先级

### P0：先处理重复连接和重复认证

1. **修复 push 短命连接退避**  
   只有连接持续达到本地稳定性窗口后才重置 backoff；记录 session lifetime、连续短命次数，加入 jitter 和 circuit breaker。不要仅凭曾经 ready 就重置为 1 秒。

2. **修复 NOOP 误判超时**  
   判定 timeout 前先 drain 已到达的长连接帧并观察 NOOP 回复；或引入独立 reader task，统一分发通知、RPC 回复和 NOOP 回复。

3. **Ticket handshake single-flight + compare-and-clear**  
   为 per-host handshake 加 async mutex/watch；cache entry 增加 generation，失败时只清除自己使用的 ticket。Push handshake 取得的 ticket 应写入同一 cache。

4. **Heartbeat single-flight**  
   增加 `push_state = Down | Connecting | CatchingUp | Ready | Backoff`。Push connecting/catching-up 期间延后 polling heartbeat，或保证长、短 heartbeat 不能同时在途。

5. **登录准入保留锁并等待在途请求**  
   将准入 guard 转移给登录任务，或设置有期限的排队；登录 deadline 应包含排队时间。登录前使用与 scheduled renewal 相同的 quiet/admission 机制，等待 counted session requests 和 operation gates。

6. **Outcome unknown 不自动重试**  
   对可能已提交但本地未确认的非幂等请求返回明确的 `outcome_unknown`，要求查询或对账，不要返回普通可重试的 `session_superseded`。

### P1：强化状态一致性和单写入者

7. **Saved source 明确回退**  
   Profile saved login 因文件损坏、不兼容或 cookie 过长不可用时，若 daemon state 的身份、设备和 generation 一致，应尝试 state 来源；只有 saved trust 被服务器明确拒绝时才进入 QR。

8. **统一 cookie 约束并暴露完整性状态**  
   统一 Profile、投影和 `AccountState` 的 cookie 长度规则。登录后若 `auto_auth_key`、`key_info` 或数据库密码不完整，应在状态 API 中明确标记 saved trust 不完整，而不是忽略投影错误。

9. **已接受未安装恢复**  
   manual auth 成功后、安装前取消或安装失败时，把已接受状态加密 journal 化，允许本地恢复安装，避免再次批准。

10. **Manual auth 单次提交栅栏**  
    `LoginAttempt` 增加 submitted/uncertain 状态。Exchange 一旦可能已提交，即使响应处理失败，也不应允许同一 attempt 再次 complete。

11. **每次 Profile 写入前复核 lease**  
    `write_options` 应验证 lease 存在且对应当前 Profile；最好传入 ownership token，而不是只传布尔值。Saved login 读取、投影和登录发起前也应重复检查官方 Profile 是否被其他进程打开。

12. **Worker 监督与启动回滚**  
    只有全部子 worker 成功启动后才标记已启动；保存 generation 和 `JoinHandle`，异常退出时有界退避重启，并暴露最后运行时间和退出原因。

13. **错误退避作为硬 deadline**  
    Wake 不能越过错误后的最早重试时间；或在 tick 失败时清除已累积 wake permit。

14. **持久化 renewal 防循环状态**  
    将 renewed session 的 unproven source、authorization generation 和 issued time 跨重启保留，并记录 renewal trigger、结果和频率。

### P2：减少客户端竞态和无意义重试

15. Client UI 登录使用 Web Locks，storage 更新使用 compare-and-swap；服务端提供查询当前活动登录 operation 的接口。
16. CLI 默认复用未完成 login attempt 的 idempotency key，直到 operation 终态被确认。
17. 对永久性本地、配置、协议错误进入更长熔断；HTTP 429/503 解析并遵守 `Retry-After`。
18. 限制账号级短连接并发，对相同只读请求做 in-flight coalescing。
19. 投影 pending 增加有界退避的本地 journal 重放；只重放本地投影，不重新认证。

### P3：日志与监控

建立 per-account、持久化但有界的指标，至少包括：

- login attempt 的 source、strategy、阶段、结果、service code；
- renewal trigger、结果、距上次 renewal 的时间；
- push session 建立耗时、ready 时间、断开时间、session lifetime、连续短命次数、backoff；
- NOOP 发送、回复到达和本地观察延迟；
- 长、短 heartbeat 来源、间隔和重叠次数；
- ticket cache hit/miss、handshake 次数、invalidate 原因和 generation；
- worker pass 耗时、失败 code、wake reason、next delay；
- Profile lease 冲突和官方客户端疑似运行；
- saved-login projection pending 时长和 generation。

日志只记录不可逆短标识、generation 和 operation ID，不记录 cookie、`auto_auth_key`、数据库密码等秘密。

## 建议的第一批修改顺序

如果后续进入实现阶段，建议先做一个小而可验证的稳定性补丁包：

1. Push session lifetime + backoff jitter；
2. NOOP 回复 drain 后再判定超时；
3. Ticket single-flight + generation invalidate；
4. Push connecting 状态抑制 polling heartbeat；
5. 登录准入保留锁并等待在途请求；
6. Profile saved login 失败时回退一致的 daemon state。

对应测试应覆盖：ready 后立即断开多次、NOOP 回复已到达但延迟读取、并发 ticket cache miss、push 初始化与 worker tick 重叠、在途请求期间发起登录、Profile saved login 损坏但 daemon state 可用。

这批修改的目标是减少本地可证明的重复连接、重复 handshake、重复 heartbeat 和不必要 QR 登录，不涉及绕过微信检测机制，也不能保证账号永不被限制。
