# Agent WeChat 第三阶段只读审计报告

## 1. 审计环境与基准

- 项目：`thisnick/agent-wechat`
- 审计提交：`06ecc2f2def6cee634e3f5df248ac4eb4d7bfb31`
- `crates/` 指 `packages/native-client-rust/crates/`
- 本轮只读：未修改源码或配置，未构建，未部署，未登录微信，未发送请求，未操作真实账号，未清理或迁移数据库。
- 本报告不构造官方客户端检查数据，不修改设备身份，不提出规避风控的协议载荷。
- 未经证实的字段差异不标记为风控原因。

分类标准：

- **A**：已证实的软件缺陷
- **B**：已证实的协议兼容性问题
- **C**：潜在问题，需要进一步证据
- **D**：当前实现有明确依据，未发现缺陷
- **E**：源码无法确认，需要外部权威协议资料

---

## 2. Issue #1610 五项审计

### 2.1 `DEFAULT_COMPUTER_NAME`

**分类：B，已证实的协议兼容性问题；严重程度 High；建议修复风险告知和默认部署策略，不建议把改名当作安全保证。**

定义：

- `crates/wechat-core/src/computer_name.rs:9`

```rust
pub const DEFAULT_COMPUTER_NAME: &str = "agent-wechat";
```

Core 初始化：

- `crates/wechat-core/src/runtime.rs:546`

```rust
computer_name: Mutex::new(Self::DEFAULT_COMPUTER_NAME.into()),
```

配置校验与读取：

- `computer_name.rs:13-38`
- `check_computer_name`：修剪后 1–100 UTF-8 字节、无控制字符
- `configure_computer_name`：写入 daemon 级 Mutex
- `computer_name()`：Mutex 中毒时回退默认值

配置优先级：

1. 环境变量 `AGENT_WECHAT_COMPUTER_NAME`
2. `server/config.toml` 的 `computerName`
3. 默认值 `agent-wechat`

证据：

- `crates/wx/src/config.rs:57`
- `config.rs:127`
- `config.rs:286-306`

hub 嵌入 API：

- `crates/wechat-hub/src/lib.rs:162-164,280-281,368-369`

实际携带字段的请求：

| 路径 | 函数 | 字段 |
|---|---|---|
| QR 创建 | `wire::qr_request`，`crates/wechat-protocol/src/wire.rs:42-47` | field 4 |
| manual auth | `wire::manual_auth`，`wire.rs:185-222` | AES field 8 |
| auto auth / renewal | `wire::auto_auth`，`wire.rs:229-253` | AES field 9 |

不携带 computer name 的请求：

- saved-device `push_login`：`wire.rs:264-287`
- login poll：`wire.rs:66-82`
- heartbeat 和普通业务 RPC 的 `base_request`

调用链：

```text
config.toml / env / hub API / DEFAULT_COMPUTER_NAME
→ Core.computer_name
→ runtime login_worker / session_auth renew_session_once / metadata renewal
→ upstream start_qr_login / start_saved_device_login / renew_session
→ LoginAttempt.computer_name 或 auto_auth 参数
→ wire::qr_request / manual_auth / auto_auth
```

证据：

- `runtime.rs:1150,1165,1210,1224,1284`
- `crates/wechat-core/src/session_auth.rs:275-276`
- `crates/wechat-core/src/metadata.rs:624,654`
- `crates/wechat-protocol/src/client.rs:334-337,446-460,585-603,667-708,759-762`
- `crates/wechat-protocol/src/account_operations.rs:677-738`

不一致与限制：

- 配置是 daemon 级，不是 per-account；多账号共享同一名称。
- 修改配置需重启 daemon；已创建的 `LoginAttempt` 继续使用旧名称。
- HTTP 登录请求的 `computerName` 已 deprecated and ignored：
  - `runtime.rs:329-333,1040`
- systemd、OpenClaw managed mode、Desktop hub 对环境变量传递有限；未写 `config.toml` 时仍落到默认值。
- 在已检查的生产路径中，未发现绕过配置写死 `"agent-wechat"` 的 secondary connection。protocol 示例固定使用 `"Rust protocol example"`：
  - `crates/wechat-protocol/examples/support/mod.rs:16-20`

实际影响：默认部署会在 QR、manual auth 和 renewal 中明文上报项目名。源码不能证明服务器如何使用该字段。

修复影响：改默认值或强制配置会影响现有部署的设备显示名和登录/renewal 字段，不影响 Profile 数据库结构；可在隔离环境用 mock upstream 测试。不得把改名宣传为消除风险。

---

### 2.2 `device_type`

**分类：B，已证实的协议兼容性问题；严重程度 High；建议披露和风险控制，不建议在无协议依据时伪造其他平台。**

生产赋值：

- official Profile saved-device：`runtime.rs:1222-1223`
- QR 新建设备：`runtime.rs:1263-1268`
- protocol 示例：`examples/support/mod.rs:16`

```rust
let mut device = DeviceProfile::generate("UnifiedPCLinux x86_64".into())?;
device.device_id = saved.identity.request_device_id()?.to_vec();
```

Issue 引用的 `runtime.rs:3026` 是测试辅助函数，不是生产赋值：

- `runtime.rs:3022-3027`

定义与校验：

- `crates/wechat-protocol/src/client.rs:55-92`
- `DeviceProfile::generate(device_type)` 接收调用方字符串
- `validate()` 只要求非空、≤1024 字节、无 NUL
- 没有平台 allowlist
- 没有根据 `target_os` / `target_arch` 适配的逻辑

新建、导入、恢复：

- daemon 新建：固定 `UnifiedPCLinux x86_64`
- baseline 导入：读取 JSON `deviceType`，`client.rs:283-291`
- 既有 `AccountState.device.device_type`：长期复用
- official Profile：ID 来自 Profile identity，type 来自 daemon 字面量，来源不一致
- 直接使用 protocol crate：调用方决定

协议路径一致性：

- `base_request` field 5：`wire.rs:31-38`
- manual auth field 9：`wire.rs:221`
- auto auth field 10、19：`wire.rs:250,253`
- sync request field 5：`wire.rs:314-324`

因此 QR、poll、push-login、manual auth、auto-auth、heartbeat、sync 和许多业务 RPC 都携带同一 device type；manual/auto auth 还重复上报。

协议依据：

- `wire.rs:1` 称 “supported native profile”
- `crates/wechat-core/src/system_control.rs:1` 称 “Linux 4.1.13.26 system controls”

这支持“项目以单一 Linux profile 实现”的解释，但不能证明在 Windows、macOS、Linux ARM64 上上报 Linux x86_64 是官方协议允许的，也不能证明它是风控原因。

修复影响：改变 device type 会改变现有账号的设备画像和后续认证字段，可能影响 saved trust；不能在无证据时直接改。隔离测试只能验证本地编码和状态迁移，不能验证服务器接受度。

---

### 2.3 `client_version`

**分类：B/E。固定值和校验是已证实事实；数值正确性需要外部协议资料。严重程度 Medium。**

定义与赋值：

- `client.rs:70-80`
- `client.rs:76`

```rust
client_version: -227271398
```

校验：

- `client.rs:89-92`

```rust
ensure!(
    self.client_version == -227271398,
    "Unsupported native client version"
);
```

十六进制转换：

```text
-227271398 as u32 = 0xF2741D1A
```

Issue 中的 `0xF274111A` 错误。

所有关键使用位置：

- 生成：`client.rs:76`
- 校验：`client.rs:90`
- baseline 导入解析：`client.rs:286-291`
- baseline 后校验：`client.rs:327`
- `AccountState::validate`：`client.rs:167-199`
- `LoginAttempt::validate_at`：`client.rs:423-428`
- 编码：`wire.rs:37`，`base_request` field 4

`base_request` 被 QR、poll、manual auth、auto-auth、push-login、heartbeat 和主要业务 RPC 共用，未发现不同请求路径使用不同 client version。

仓库内依据：

- 错误信息只说 unsupported；
- `wire.rs:1` 只说 supported native profile；
- system control 以 Linux 4.1.13.26 为基准；
- 未发现把 `-227271398` 映射到公开版本号的文档或协议定义。

判断：拒绝其他值是防止混用未验证 profile 的工程约束，有明确本地依据；但该值本身是否正确、是否对应某个官方版本，源码无法确认。

修复影响：放宽校验会影响 baseline 导入、既有状态和所有请求；没有外部协议证据时不应改。隔离测试可覆盖校验和编码，不能证明服务器兼容。

---

### 2.4 `device_id`

**分类：D/C。持久化机制总体有依据；新 ID 格式固定是已证实事实，是否构成兼容性问题需要外部证据。严重程度 Medium。**

生成算法：

- `client.rs:70-79`

```rust
let bytes = crate::crypto::random::<16>()?;
let id = format!("l{}", hex::encode(bytes)).into_bytes()[..16].to_vec();
```

结果：

- 长度 16 字节
- 首字节 `l`
- 后 15 字节小写十六进制
- 格式 `^l[0-9a-f]{15}$`
- 只保留约 60 bit 随机部分

校验：

- `client.rs:82-88`
- 只检查长度 16
- 不检查前缀、字符集或 ASCII

因此 Profile、baseline 或既有状态中的 ID 不一定符合新生成格式。

保存与恢复：

- QR 优先读取 vault device record；没有时生成并加密保存：
  - `runtime.rs:1258-1278`
- identity binding 存在时使用 Profile identity 前 16 字节：
  - `runtime.rs:1263-1268`
- 保存 device 与 Profile identity 不一致时硬失败：
  - `runtime.rs:1279-1284`
- official Profile saved-device 覆盖 ID：
  - `runtime.rs:1222-1223`
- daemon state saved-device 复用 `state.device`
- manual auth 后 attempt device 克隆进 `AccountState`
- renewal 克隆 previous state，不被服务器响应替换 device
- 重启复用加密 `AccountState.device`

正常不会意外重新生成：

- daemon 重启
- renewal
- 既有状态 saved-device
- 同一 vault device record QR 重登录
- 同一 Profile identity 恢复

可能变化：

- 删除状态和 device record 后重新 QR
- 换 Profile
- 导入另一 baseline
- managed Profile 重建且无 identity binding
- 状态损坏后新建账号状态

多账号隔离：

- device record 存在各账号自己的 control store 中；
- vault seal/open 使用 account 参数和 key 名；
- 未发现跨账号复用 device record 的路径；
- 多账号共享 computer name、device type、client version，但 device ID 分别保存。

潜在问题：

- Profile 完整 ID 超过 16 字节时只取前 16 字节；
- official Profile ID 与 daemon device type 来源不一致；
- 删除状态后新 ID 与旧 saved trust 的关联无法由源码证明。

修复影响：改变生成格式会影响新设备，不应迁移现有 ID；隔离测试可验证持久化和不一致失败。不得设计身份伪装方案。

---

### 2.5 `ClientCheckData` / `ClientCheckGetExtInfo`

**分类：B/E。空字段和无 handler 是已证实事实；字段语义和服务器要求无法确认。严重程度 High。**

#### Manual/auto auth 字段

Manual auth：

- `wire.rs:185-228`
- field 8 computer name：`wire.rs:220`
- field 9 device type：`wire.rs:221`
- field 11 空字节：`wire.rs:222`
- field 13 固定 `1000`
- field 19 固定 `b"0"`
- field 22 固定 `2`

Auto auth：

- `wire.rs:229-262`
- field 9 computer name：`wire.rs:249`
- field 10 device type：`wire.rs:250`
- field 11 `b"en"`：`wire.rs:251`
- field 12 空字节：`wire.rs:252`
- field 19 device type：`wire.rs:253`

Push login field 13 固定 `b"en"`：

- `wire.rs:281` 附近

protobuf 空字段不会被省略：

- `crates/wechat-protocol/src/protobuf.rs:55-57`

```rust
pub fn bytes(number: u32, value: &[u8]) -> Vec<u8> {
    [tag(number, 2), varint(value.len() as u64), value.to_vec()].concat()
}
```

调用链：

```text
QR/saved-device → poll → complete_login_async
→ LoginAttempt::manual_auth_request → wire::manual_auth

renewal → NativeClient::renew_session → wire::auto_auth
```

证据：

- `client.rs:446-460,606-665,711-793,854-999`
- `account_operations.rs:677-738`
- `session_auth.rs:257-332`

仓库没有把这些编号命名为 `SoftType` 或 `ClientCheckData`。不能凭空构造官方检查数据，也不能把未知字段当成已确认协议要求。

#### `ClientCheckGetExtInfo` 接收与分类

分类定义：

- `crates/wechat-core/src/system_control.rs:7-23`
- `NoLocalEffectSystem::ClientCheckWithoutHandler`
- classification `"client_check_without_handler"`

解析函数：

- `parse_no_local_effect_system`
- `system_control.rs:139-270`
- ClientCheck 分支：`system_control.rs:216-226`

精确匹配条件：

- message type 10002
- `from == "weixin"`
- `to == own_username`
- `peer == "weixin"`
- 非 outgoing
- 子字段恰好 `ReportContext`、`Basic`、`Cellular`
- XML 大小、DTD、namespace、节点数等安全限制

解析只验证形状，不消费字段值构造响应。

消费方：

- `crates/wechat-core/src/sync_commands.rs:148-220`
- `apply_message_controls`
- 命中处理：`sync_commands.rs:209-219`

```rust
retain_control_raw(account, command, receipt)?;
count_sync(... classification: control.classification());
store.put_runtime(account, receipt, b"1")?;
return Ok(None);
```

实际行为：

1. 原始 command 加密保留；
2. 内存计数增加；
3. receipt 标记完成；
4. 不保存普通消息；
5. 不发送协议应答；
6. 不触发异步 handler；
7. sync batch 可继续完成，cursor 可推进。

形状不匹配时：

- `parse_no_local_effect_system` 返回 `None`
- 进入 `message_blocker`：
  - `crates/wechat-core/src/sync_projection.rs:115-220`
  - `sync_projection.rs:184` 识别 system kind
- 进入 `skip_unsupported_command`：
  - `sync_projection.rs:517-548`
- 保存 raw、skipped label、receipt
- 同样不回包

未发现已实现但未注册的 handler。当前无 handler 的原因在源码注释中是：该形式被归类为 Linux 4.1.13.26 下无本地 profile effect 的 system control：

- `system_control.rs:1`
- `system_control.rs:134-138`

这只能证明本地设计意图，不能证明服务器允许跳过。

同步完整性影响：

- 精确匹配和形状不匹配都不会阻塞 batch；
- receipt 完成后重放会跳过该 command；
- 原始 command 被保留，可事后检查；
- 但协议应答缺失是否影响服务器侧状态，源码无法确认。

测试覆盖：

- `system_control.rs:305-425` 覆盖精确分类和无效形状；
- `sync_projection.rs:1369,1425-1524` 覆盖 raw、receipt 和冲突；
- `sync_projection.rs:1524-1580` 覆盖 unsupported controls 跳过和 cursor 释放；
- 未发现测试证明服务器期望应答或不应答。

---

## 3. 前两轮遗留问题复核

### 3.1 认证与续期状态机

```text
push/heartbeat/sync/session request
        |
        | typed ServiceRejected -13
        v
fenced_request
        |
        v
logout_rejected_session
        |
        +-- desired/fence 已变化 --> 不 logout，返回原错误
        |
        +-- auth_rejected
                |
                v
        renew_session_once
                |
                +-- Accepted --> 保存新 session，写 renewed event
                +-- NotSent --> 不 logout
                +-- Rejected/Failed/AlreadyRenewed
                        |
                        v
                logout_local
                        |
                        v
                account.connection auth_required event
```

关键函数：

- `ServiceRejected::is_session_rejected`：`crates/wechat-protocol/src/errors.rs:193-225`
- `auth_rejected`：`runtime.rs:469-471`
- `fenced_request`：`session_auth.rs:187-228`
- `renew_session_once`：`session_auth.rs:257-332`
- `logout_rejected_session`：`session_auth.rs:386-446`
- `logout_local`：`session_auth.rs:334-359`

`-13` 分类边界：

- 必须是类型化 `ServiceRejected`；
- service 必须在 session boundary 列表中；
- 错误字符串不算；
- saved-device `-2017` 另有 trust rejected 分类：
  - `runtime.rs:472-477`

`-100` 处理：

- 没有独立常量或特殊分支；
- renewal 返回任意 `ServiceRejected` 时记录 outcome `Rejected` 和原 service code：
  - `session_auth.rs:320-330`
- 事件结构注释把 `-100` 写成另一设备接管后的示例：
  - `crates/wechat-core/src/event_payloads.rs:330-347`
- 这是项目经验解释，不是服务器语义证明。

防重复 renewal：

- 同一被拒 session 只 renewal 一次；
- renewal 产生的新 session 对同类请求 unproven 时返回 `AlreadyRenewed`；
- account lock 串行化被动 renewal；
- fence 防止旧 session 结果写回。

定时 renewal：

- 默认 24 小时，最小 5 分钟；
- 失败 10 分钟起退避，最长 6 小时；
- 被拒绝不 logout；
- 证据：`crates/wechat-core/src/session_renewal.rs:13-24,244-365`

软件自身导致的不必要登出或重复请求：

- 已证实：push 短命连接退避重置、NOOP 误判超时、ticket 竞态、heartbeat 重叠、登录准入竞态、Profile saved login 不回退、worker 监督缺失、wake 绕过退避；
- 这些属于 A 类稳定性缺陷；
- `-13` 后只 renewal 一次、失败后停止自动重连，本身是保守设计，未发现 logout 后 daemon 自行 QR 登录。

崩溃恢复：

- renewal 请求已发送但进程崩溃时，本地无法知道服务器是否接受；
- 重启后依赖既有 state、desired、logged-out 和 validated-generation；
- 若新 session 已保存但 renewed event 未写，状态与事件可能不一致；
- 若 logout 已生效但 auth_required event 未写，账号已登出但事件时间线缺失。

### 3.2 同步和持久化数据流

```text
WeChat sync batch
→ stage_sync_stream
   ├─ apply_intents(id, sealed payload, pending, created_at, stream)
   ├─ runtime received-cursor = sealed cursor
   ├─ runtime cursor-projection-needed = 1
   └─ runtime apply-origin:{batch} = live/catchup
   [同一 SQLite transaction]
→ project_pending_inner
   ├─ receipt projected:{batch}:{index} 已存在 → 跳过
   ├─ apply_sync_command
   │    ├─ retain sync-control:{receipt} sealed raw
   │    ├─ 可选 skipped-control:{receipt} label
   │    └─ put receipt = 1
   └─ 全部成功 → finish_sync: apply_intents.state = projected
      有 blocker → block_sync + projection.blocked event
```

证据：

- `crates/wechat-store/src/operations.rs:762-820`，`stage_sync_stream`
- `runtime.rs:2124-2225`，`project_pending_inner`
- `runtime.rs:2175-2185`，receipt 格式和跳过逻辑
- `operations.rs:980-988`，`finish_sync`
- `sync_projection.rs:436-456`，`retain_control_raw`
- `sync_projection.rs:517-548`，`skip_unsupported_command`

原始 command 存储：

- 每账号 sidecar：`agent/control.sqlite`
- runtime 表：key/value，无 timestamp 列
- raw key：`sync-control:projected:{batch_id}:{index}`
- value：vault seal 后的 command payload
- receipt key：`projected:{batch_id}:{index}`，value `b"1"`
- skipped label key：`skipped-control:projected:{batch_id}:{index}`，value 为 JSON label
- batch journal：`apply_intents`，payload 为 sealed batch，含 `created_at`

重要区别：

- **精确匹配**的 `ClientCheckGetExtInfo` 只保存 raw 和 receipt，不保存 `skipped-control` label；
- **形状不匹配**才保存 `skipped-control` label，其中 `systemKind = "ClientCheckGetExtInfo"`；
- 因此 `wx store usage` 的 `skippedControls` 不能完整统计精确匹配命中。

storage usage：

- `crates/wechat-store/src/storage_usage.rs:23-102`
- `storage_usage.rs:324-388`
- 只统计 `skipped-control:` 和旧 `blocked-control:` label

保留策略：

- skipped controls：每 form 最多 32、总数 512、30 天；
- paired raw 随 retained skipped label 保留；
- applied control raw 一般 7 天；
- sync batch payload：pending/blocked 时保留，message batch 最新 256，7 天后清理；
- receipt：7 天，且 owning batch 未完成时保留；
- events：最新 10,000 条。

证据：

- `crates/wechat-store/src/retention.rs:10-35`
- `retention.rs:93-99`
- `retention.rs:462-468`
- `crates/wechat-store/src/lib.rs:88-112`

精确匹配 ClientCheck 的 raw 属于 applied control，不属于 skipped-control paired raw，因此通常按 7 天 raw 策略清理，而不是 30 天 skipped 策略。这是可追溯性缺口。

多账号隔离：

- 每账号独立 control.sqlite；
- runtime key 不含 account，但数据库本身按账号隔离；
- vault seal/open 带 account 参数；
- 未发现跨账号串用 raw、receipt 或 cursor 的路径。

### 3.3 日志和可追溯性

结构化事件：

- `append_event` 在 transaction 中插入 event 并 trim：
  - `operations.rs:532-541`
- event 含 sequence、kind、data_json、created_at；
- created_at 为 RFC3339；
- events 查询按 sequence 排序：
  - `operations.rs:542-570`
- 最新事件查询：
  - `operations.rs:554-570`

账号连接事件结构：

- `event_payloads.rs:319-386`
- 含 authentication、renewal outcome、renewal service code、service code、source、state；
- 不含 session generation、device ID、computer name、认证方式细节。

daemon.log：

- append 打开并重定向 stdout/stderr：
  - `crates/wx/src/daemon.rs:294-299,434,463,554`
- 未发现轮转逻辑；
- scheduled renewal 失败写 `eprintln!`；
- `logout_rejected_session` 只写 store event，未发现对应文本日志；
- push reconnecting 只写去重 store event。

内存计数：

- ClientCheck 精确匹配只增加 loop count；
- 进程重启后丢失；
- 与持久化 raw/receipt 不一致。

时间线还原能力：

- 可以还原 `-13 → renewal outcome → logout/auth_required` 的关键事件，前提是 event 未被 trim 且写入成功；
- 不能完整还原 ClientCheck 命中时间；
- 不能确定每次认证的完整字段组合；
- 不能把 ClientCheck 与后续 `-13` 可靠关联到同一 session generation；
- 不能仅凭先后顺序认定因果。

---

## 4. ClientCheck 证据留存专项

### 存储位置与生命周期

```text
sync batch staged
  apply_intents.created_at = batch 接收/暂存时间
  received-cursor 更新
        |
        v
command 投影
  exact match:
    sync-control:projected:{batch}:{index} = sealed raw
    projected:{batch}:{index} = 1
    memory count += 1
  shape mismatch:
    sync-control:... = sealed raw
    skipped-control:... = JSON label
    projected:... = 1
        |
        v
retention
  exact raw: 一般 7 天
  skipped pair: 32/form, 512 total, 30 天
  receipt: 7 天
  batch payload: 最新 256 / 7 天
```

保存记录包含：

- 账号：由 control.sqlite 所属账号确定；
- batch ID：包含在 receipt key 中；
- command index：包含在 receipt key 中；
- raw payload：sealed；
- batch created_at：`apply_intents.created_at`；
- origin：`apply-origin:{batch}`，但保留期较短。

不包含：

- 单 command 接收时间；
- sync sequence 的明文索引；
- session generation；
- ClientCheck classification 的持久化标签（精确匹配时）；
- 与 account.connection event 的外键关联。

现有只读查询：

- `wx events` 可读 account events：
  - `crates/wx/src/main.rs:313-325,717-731`
- `wx store usage` 可看 skippedControls 聚合：
  - `sync_projection.rs:517-522`
  - `storage_usage.rs:356-388`
- 未发现现有 CLI/API 能按 ClientCheck 精确匹配列出 raw、receipt、时间和次数；
- 直接读 control.sqlite 属于内部存储检查，不是受支持的诊断 API。

重启后追溯：

- raw、receipt、batch、event 在保留期内可追溯；
- 内存 count 丢失；
- runtime row 无 timestamp，只能靠 batch created_at 和 retention-day marker 推断大致时间；
- retention-day marker 机制：
  - `retention.rs:55-65`

非原子窗口：

精确匹配路径顺序：

1. `retain_control_raw` 单独 `put_runtime`
2. `count_sync` 内存计数
3. `put_runtime(receipt, b"1")`

崩溃窗口：

- raw 成功、receipt 失败：重放时 raw 已存在且内容一致则继续，随后写 receipt；不会重复协议应答，因为本来就没有应答。
- raw 失败：command 未完成，batch 保持 pending/blocked，后续重试。
- receipt 成功、finish_sync 失败：batch 仍 pending，重放时 receipt 跳过，最后再次 finish。
- receipt 与 raw 内容冲突：`sync_control_receipt_conflict`，阻止错误覆盖。

形状不匹配路径顺序：

1. retain raw
2. count
3. put skipped label
4. clear blocked label
5. enqueue unsafe push
6. put receipt

这些是多个独立 store 操作，不是同一 transaction。崩溃可能留下 raw/label 已保存但 receipt 未保存的状态；重放依赖幂等写入和 conflict 检查恢复。

---

## 5. 认证字段与故障事件关联

可以确认：

- 登录 operation 的方式和结果保存在 operations 表；
- renewal 成功写 renewed event；
- `-13` 后 renewal 失败写 auth_required event；
- event sequence 和 created_at 可确定本地事件顺序；
- source 表示被拒请求类型，如 push、heartbeat、sync。

不能确认：

- 每次 manual/auto auth 的完整字段值；
- 当时 computer name 是否为默认值；
- device type/version 是否与当前 state 一致；
- ClientCheck 是否在同一 session generation 内出现；
- 认证请求发送与服务器响应之间的精确时间；
- event 写入失败时是否还有文本日志备份。

日志缺失点：

- ClientCheck 精确匹配无持久化事件；
- push reconnecting 按分钟去重；
- worker failure 按分钟去重；
- logout event 在 logout_local 之后单独 append；
- renewal 成功先保存 state，再写 event，中间崩溃会造成状态与事件不一致。

---

## 6. 完整故障时间线评估

目标链：

```text
ClientCheckGetExtInfo
→ 后续同步活动
→ push -13
→ renewal
→ -100
→ logout_local
→ auth_required
```

| 事件 | 持久化 | 时间精度 | 可关联性 |
|---|---|---|---|
| ClientCheck 精确匹配 | raw + receipt，无 label/event | batch created_at | 账号、batch、index |
| ClientCheck 形状不匹配 | raw + skipped label + receipt | batch created_at | 账号、batch、index、systemKind |
| 后续同步活动 | batch、receipt、部分 event | batch/event 时间 | 账号、batch |
| push -13 | auth_required event 中的 source/serviceCode | event RFC3339 | 账号、source |
| renewal 尝试 | 成功有 renewed event；失败合并在 auth_required event | event 时间 | outcome、service code |
| renewal -100 | auth_required event | event 时间 | service code |
| logout_local | logout operation、logged-out、logout-epoch | operation 时间 | 账号 |
| auth_required | account.connection event | event RFC3339 | 账号、source |

不能可靠确定：

- ClientCheck 与 `-13` 是否同一 session generation；
- ClientCheck 精确命中次数；
- 每次认证字段组合；
- 异步任务是否造成事件写入顺序与服务器事件顺序不同；
- ClientCheck 是否导致 `-13`。

本地证据链只能证明时间先后和本地处理结果，不能证明风控因果。

---

## 7. 一致性矩阵与崩溃窗口

| 操作组合 | 原子性 | 崩溃后果 | 恢复方式 |
|---|---|---|---|
| batch insert + received-cursor + origin | 同一 transaction | 全部成功或全部回滚 | 重新接收或 replay pending |
| raw retain + receipt | 非原子 | raw 已存、receipt 未存 | replay，raw conflict check 后写 receipt |
| skipped label + receipt | 非原子 | label 已存、receipt 未存 | replay 幂等覆盖 |
| receipt + finish_sync | 非原子 | batch 仍 pending | replay 跳过已 receipt command，再 finish |
| cursor staging + projection | cursor 先推进，projection 后完成 | cursor 超前于 profile 投影 | pending batch journal replay |
| renewal state save + renewed event | 非原子 | 新 session 已保存，event 缺失 | 以 state 为准，事件时间线缺口 |
| logout_local + auth_required event | 非原子 | 已登出，event 缺失 | operation/logged-out 可证明登出 |
| account event insert + trim | 同一 transaction | 不会半写 | sequence 连续性检查 |
| append_event_once receipt + event | 同一 transaction | 不重复事件 | receipt 冲突回滚 |

证据：

- batch/cursor transaction：`operations.rs:802-820`
- append_event transaction：`operations.rs:532-541`
- append_event_once：`crates/wechat-store/src/event_receipts.rs:37-52`
- raw/receipt 分离：`sync_commands.rs:209-219`
- skipped 分离：`sync_projection.rs:531-546`
- finish_sync：`operations.rs:980-988`

主要风险不是消息永久丢失，而是：

- 重复投影尝试；
- 事件时间线缺口；
- cursor 已推进但 profile 投影未完成；
- raw/receipt/label 保留期不一致；
- 精确匹配 ClientCheck 证据比 skipped label 更早被清理。

---

## 8. 现有只读诊断能力

| 需求 | 现有能力 | 限制 |
|---|---|---|
| 最近认证时间及方式 | login operation、account status、events | 不含完整认证字段 |
| 最近 session 拒绝 | account.connection event | 依赖 event 未 trim |
| 最近 renewal outcome/code | renewed/auth_required event | 定时 renewal 失败主要在文本日志和 schedule |
| 最近 logout/auth_required | logout operation、event、logged-out | event 可能缺失 |
| ClientCheck 命中记录 | raw/receipt 内部存储；skipped 聚合 | 精确匹配无公开查询、无次数 |
| sync cursor 与 receipt | 内部 runtime/apply_intents | 无公开只读摘要 API |
| 持久化完整性 | store usage、pending/blocked count | 不能证明 raw/label/receipt 成对完整 |
| daemon 日志 | `wx daemon logs` | 无轮转，事件不完整镜像 |

诊断输出不应包含 session key、auto_auth_key、cookie、token、私钥或完整 raw payload。现有 account event 和 storage usage 基本符合该边界；直接导出 raw command 不符合。

---

## 9. 问题证据矩阵

| 问题 | 分类 | 严重程度 | 建议修复 | 影响现有数据 | 隔离测试 |
|---|---|---|---|---|---|
| 默认 computer name | B | High | 风险告知、默认策略 | 设备显示名 | 是 |
| device_type 全平台固定 | B | High | 披露、fail-closed 评估 | saved trust 可能受影响 | 本地可测 |
| client_version 固定 | B/E | Medium | 文档说明，不擅自改 | 全部请求 | 本地可测 |
| device_id 新格式固定 | C/E | Medium | 不迁移现有 ID | 新设备 | 是 |
| manual/auto 空字段 | B/E | High | 披露未实现，不构造载荷 | 认证路径 | 编码可测 |
| ClientCheck 无 handler | B/E | High | 披露、可观测性 | sync 状态 | mock 可测 |
| ClientCheck 精确匹配无持久化 label/event | A | Medium | 增加结构化事件 | store 新增记录 | 是 |
| raw/receipt/label 非原子 | A/C | Medium | 合并 transaction 或幂等恢复测试 | store | 是 |
| cursor 先于 projection | D | Medium | 保持 journal replay，补诊断 | 无 | 是 |
| logout/event 非原子 | A | Medium | 同 transaction 或补写恢复 | event | 是 |
| daemon.log 无轮转 | A | Low | 轮转和保留上限 | 日志文件 | 是 |
| push 1 秒重连循环 | A | High | lifetime-aware backoff | 无 | 是 |
| NOOP 误判超时 | A | High | drain frames / reader task | 无 | 是 |
| ticket 竞态 | A | Medium | single-flight + generation | 无 | 是 |
| heartbeat 重叠 | A | Medium | 状态合并、single-flight | 无 | 是 |
| 登录准入竞态 | A | High | 保留锁、等待在途请求 | 无 | 是 |
| Profile saved login 不回退 | A | Medium | 区分本地损坏与服务器拒绝 | 登录状态 | 是 |
| worker 监督缺失 | A | Medium | JoinHandle 监督 | 无 | 是 |
| wake 绕过退避 | A | Medium | 保留 error deadline | 无 | 是 |
| README 风险提示靠后 | A | High | 顶部警告 | 无 | 文档检查 |

---

## 10. 已证实缺陷清单

以下有充分证据支持正常工程修复：

1. Push 短命连接 backoff 重置为 1 秒；
2. NOOP 回复已到达但未读取时误判超时；
3. ticket cache miss 无 single-flight，invalidate 无 generation 校验；
4. push 初始化期间 heartbeat 重叠；
5. 登录准入不保留账号锁、不等待在途请求；
6. Profile saved login 本地失败时不回退 daemon state；
7. worker/push task 监督缺失；
8. wake 绕过 worker error backoff；
9. Client/CLI 登录 idempotency 缺口；
10. ClientCheck 精确匹配无持久化 label/event，内存计数重启丢失；
11. raw、skipped label、receipt 多步写入非原子；
12. logout 与 auth_required event 非原子；
13. renewal state 保存与 renewed event 非原子；
14. daemon.log 无轮转；
15. README 和首次登录风险提示不足；
16. 精确匹配 ClientCheck raw 保留期短于 skipped-control 证据。

---

## 11. 待进一步验证清单

以下不能仅凭源码确认：

1. `SoftType`、`ClientCheckData` 的确切字段编号和语义；
2. 官方客户端是否应答 `ClientCheckGetExtInfo`，以及应答内容和时限；
3. `client_version = -227271398` 对应的官方版本；
4. device type 与实际平台不一致是否被服务器检查；
5. device ID 格式是否被服务器检查；
6. 默认 computer name 是否被用于账号限制；
7. `-13`、`-100` 的确切服务器语义；
8. 历史登录是否留下风险标记；
9. 修改任一字段是否改变风险；
10. 同步限制是否针对该项目协议特征批量执行。

缺少的证据包括权威协议资料、官方客户端同版本记录、受影响与未受影响账号对照、完整本地事件时间线和服务器侧判定规则。

---

## 12. 建议修复顺序

### 第一优先级：风险控制与可观测性

1. README、安装文档、Desktop 首次登录顶部警告；
2. 已限制账号停用指引；
3. ClientCheck 精确匹配结构化事件；
4. logout/renewal 事件与状态一致性；
5. 只读诊断摘要，不导出凭证或 raw payload；
6. daemon.log 轮转。

副作用：新增事件会增加 store 写入和保留量；需控制字段，不记录 ReportContext 原文。隔离测试可用合成 sync command。

### 第二优先级：稳定性缺陷

1. Push backoff、NOOP drain、ticket single-flight；
2. heartbeat 合并；
3. 登录准入和在途请求 fence；
4. Profile saved login 回退；
5. worker 监督和 wake 退避。

副作用：可能改变重连时序、登录排队和错误返回；需 mock upstream 和崩溃恢复测试。不影响 Profile 数据库结构。

### 第三优先级：持久化一致性

1. raw + label + receipt 合并 transaction，或证明现有幂等恢复覆盖全部崩溃窗口；
2. logout epoch、logged-out、operation、event 一致性；
3. renewal state 与 event 一致性；
4. 精确匹配 ClientCheck 证据保留策略与 skipped label 对齐。

副作用：store transaction 范围扩大可能增加锁持有时间；需测试并发、崩溃注入和 retention。

### 暂不应直接修改

1. 不擅自改变 device type、client version、device ID 格式；
2. 不构造 ClientCheckData 或 ClientCheck 应答；
3. 不把改 computer name 当作安全修复；
4. 不迁移现有 device ID 或 saved trust；
5. 不在无协议证据时放宽 client_version 校验。

原因：这些字段直接影响认证和设备画像，本地测试无法证明服务器接受度，错误修改可能破坏现有 Profile、saved trust 和账号状态。

---

## 13. 最终结论

当前源码中，已经有充分证据支持进行正常工程修复的是：

- 重连、heartbeat、ticket、登录准入、worker 监督等稳定性缺陷；
- ClientCheck 精确匹配无持久化事件、raw/receipt/label 非原子、logout/event 非原子等可观测性和一致性问题；
- daemon.log 无轮转；
- README 和首次登录风险提示不足。

还不能动的是：

- device type、client version、device ID 格式；
- manual/auto auth 未知字段；
- `ClientCheckGetExtInfo` 应答构造；
- 以改名或改指纹为目标的协议修改。

原因不是这些问题不存在，而是源码只能证明字段固定、为空或无 handler，不能证明官方协议要求和服务器判定规则。没有外部权威证据时直接修改，既不能证明降低风险，也可能破坏现有账号、Profile 和 saved trust。

在维护者给出明确协议依据和风险说明前，真实重要账号继续登录、保活和自动重连的风险仍为高。
