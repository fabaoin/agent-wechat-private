# Agent WeChat 第二轮只读技术审计报告

审计基准：`thisnick/agent-wechat`，提交 `06ecc2f2def6cee634e3f5df248ac4eb4d7bfb31`。

本报告只分析源码实现、调用链和本地行为。不修改源码，不修改客户端指纹，不构造规避载荷，不运行项目，不操作真实账号。

路径中的 `crates/` 均指 `packages/native-client-rust/crates/`。

## 执行结论

Issue #1610 的核心源码指控大体成立，但有几处需要修正或限定：

1. 默认 computer name 确实是 `agent-wechat`，但当前版本已经可以配置；问题在于默认值和默认部署路径。
2. daemon 新建设备时，`device_type` 确实全平台固定为 `UnifiedPCLinux x86_64`；导入或既有状态可以保留其他值。
3. `client_version` 确实固定为 `-227271398`，且校验拒绝其他值。Issue 给出的十六进制 `0xF274111A` 有误，正确值是 `0xF2741D1A`。
4. 新生成 `device_id` 确实恒为 `l` 加 15 位小写十六进制字符；但校验只要求 16 字节，Profile 或导入 ID 不一定符合该格式。
5. manual/auto auth 中确实存在零长度字段和固定 `b"en"`，且 protobuf 编码器不会省略零长度字段。字段是否就是官方协议中的 `SoftType`、`ClientCheckData`，无法仅凭本仓库证实。
6. `ClientCheckGetExtInfo` 确实被显式分类为无 handler，当前实现不发送协议应答；但原始 command 会被加密保留，并产生内存计数或 skipped-control 标签。
7. 用户报告的 `push -13 → renewal -100 → 本地 logout` 顺序与源码调用链一致。`-100` 本身没有独立特殊分类，它是在原 session 已被 `-13` 拒绝后，唯一一次 renewal 被拒绝的 service code。
8. 本地 logout 后，daemon 本身不会自动 QR 登录、继续 push、polling heartbeat 或定时 renewal。外部 watchdog、插件或用户显式调用登录不在该 fence 的控制范围内。

综合源码事实和 Issue 中的同步用户报告，真实重要账号的当前风险应评估为**高**。但源码不能证明服务器检查了哪些字段，也不能证明 72 小时限制由哪一项字段、哪一次请求或哪段历史登录触发。

---

# 一、固定客户端特征与完整源码调用链

## 1.1 `DEFAULT_COMPUTER_NAME`

### 定义与配置来源

默认值定义于：

- `crates/wechat-core/src/computer_name.rs:9`

```rust
pub const DEFAULT_COMPUTER_NAME: &str = "agent-wechat";
```

Core 初始化时直接使用该默认值：

- `crates/wechat-core/src/runtime.rs:546`

配置校验和读取位于：

- `crates/wechat-core/src/computer_name.rs:13-38`
  - `check_computer_name`
  - `configure_computer_name`
  - `computer_name`

校验规则为修剪后 1–100 UTF-8 字节、不允许控制字符。若内部 Mutex 中毒，`computer_name()` 还会回退到默认值：

- `computer_name.rs:34-38`

CLI/daemon 配置解析位于：

- `crates/wx/src/config.rs:57`，读取 `AGENT_WECHAT_COMPUTER_NAME`
- `config.rs:127`，fallback config 使用默认值
- `config.rs:286-306`，解析 `computerName` 和环境变量
- `config.rs:304-306`，环境变量优先，其次配置文件，最后默认值

hub 嵌入 API 也可以设置：

- `crates/wechat-hub/src/lib.rs:162-164`
- `lib.rs:280-281`
- `lib.rs:368-369`

文档说明配置来源和生效时机：

- `docs/src/content/docs/reference/configuration.mdx:16`
- `configuration.mdx:28`
- `configuration.mdx:42`

### 配置粒度与生效范围

这是 daemon 级配置，不是 per-account 配置。同一 daemon 下多个账号共享同一个 computer name。

`AccountState` 不保存 computer name，因此：

- 配置变化后，下一次 manual auth 或 renewal 会使用新名称；
- 已经创建的 `LoginAttempt` 继续使用创建时保存的旧名称；
- 修改配置需要重启 daemon；
- HTTP 登录请求中的 `computerName` 已被标记为 deprecated and ignored，不能单次覆盖：
  - `runtime.rs:329-333`
  - `runtime.rs:1040`

systemd、OpenClaw managed mode 和 Desktop 本地 hub 对环境变量的传递存在限制；若没有写 `config.toml`，这些部署仍会落到默认值。这一点在配置文档中已经明确说明。

### 进入协议包的路径

协议层不读取配置，而是由调用方传入 `computer_name`。

QR：

- `crates/wechat-protocol/src/client.rs:585-603`
- `client.rs:606-665`
- `wire::qr_request`：`crates/wechat-protocol/src/wire.rs:42-47`
- computer name 编码为 field 4

Saved-device：

- `client.rs:667-708`
- `client.rs:711-793`
- `LoginAttempt.computer_name`：`client.rs:334-337`
- attempt 写入名称：`client.rs:759-762`

Manual auth：

- `LoginAttempt::manual_auth_request`：`client.rs:446-460`
- `wire::manual_auth`：`wire.rs:185-222`
- computer name 编码为 AES 数据 field 8：`wire.rs:220`

Auto-auth / renewal：

- `NativeClient::renew_session`：`crates/wechat-protocol/src/account_operations.rs:677-738`
- `wire::auto_auth`：`wire.rs:229-253`
- computer name 编码为 AES 数据 field 9：`wire.rs:249`

QR refresh 保留原 attempt 名称：

- `client.rs:1017-1023`

### 对 Issue 的修正

Issue 说 QR、manual auth、auto auth 都上报 computer name，这一点成立。

但 saved-device 的 push-login 请求本身不带 computer name：

- `wire::push_login`：`wire.rs:264-287`

Poll 请求也不带 computer name：

- `wire::poll_request_at`：`wire.rs:66-82`

准确说法是：saved-device 先保存名称，手机批准后在 manual auth 中上报。

### 是否存在绕过配置的固定值

在已检查的登录、renewal、metadata 和 media 生产路径中，没有发现绕过 daemon 配置、直接写死 `"agent-wechat"` 的 secondary connection。

已确认的例外：

- protocol 示例固定使用 `"Rust protocol example"`：
  - `crates/wechat-protocol/examples/support/mod.rs:16-20`
- 直接嵌入 `wechat-protocol` 的调用方可以传入任意名称，协议层没有默认值。

metadata 路径的 renewal 也使用 daemon 配置：

- `crates/wechat-core/src/metadata.rs:624`
- `metadata.rs:654`

### 事实、推断与未知

**源码事实：**

- 默认值是 `agent-wechat`；
- 当前版本可配置；
- 默认部署会在 QR、manual auth 和 auto-auth 中上报该名称；
- 配置是 daemon 级；
- 单次登录请求不能覆盖。

**合理推断：**

- 默认部署的多个账号、多个实例会共享同一设备名；
- 若服务器记录设备名，该值是直接可识别的项目标识。

**无法证实：**

- 服务器是否把该名称用于账号限制；
- 修改名称是否改变风险；
- 历史登录记录是否已被服务器标记。

本报告不把改名作为规避措施。即使名称不同，其他固定特征仍然存在。

---

## 1.2 `device_type`

### 定义与校验

`DeviceProfile` 定义于：

- `crates/wechat-protocol/src/client.rs:55-59`

```rust
pub struct DeviceProfile {
    pub device_id: Vec<u8>,
    pub device_type: String,
    pub client_version: i32,
}
```

生成函数接收调用方传入的 `device_type`：

- `client.rs:70-80`

校验只要求：

- 非空；
- 不超过 1024 字节；
- 不含 NUL。

证据：

- `client.rs:81-88`

协议层没有平台 allowlist，也没有根据 `target_os` 或 `target_arch` 生成 device type 的逻辑。

### daemon 中的生产赋值

official Profile saved-device：

- `crates/wechat-core/src/runtime.rs:1222-1223`

```rust
let mut device = DeviceProfile::generate("UnifiedPCLinux x86_64".into())?;
device.device_id = saved.identity.request_device_id()?.to_vec();
```

QR 新建设备：

- `runtime.rs:1263-1268`

protocol 示例：

- `crates/wechat-protocol/examples/support/mod.rs:16`

Issue 引用的 `runtime.rs:3026` 是测试辅助函数 `state()` 中的构造，不是生产赋值：

- `runtime.rs:3022-3027`

其他测试构造包括：

- `crates/wechat-core/src/computer_name.rs:163` 附近的 saved state
- `crates/wechat-core/src/sync_projection.rs:1117`
- `crates/wechat-core/src/media.rs:3782,6050,6556`
- `media.rs:6373` 的 mock CDN `client_os_type`

这些测试值不能算作生产路径，但说明固定字符串被广泛用作合成设备类型。

### 是否全平台相同

**对 daemon 新建设备成立。**

daemon 没有根据 Windows、macOS、Linux ARM64 等实际环境分支。因此这些平台上新建的设备都会上报 `UnifiedPCLinux x86_64`。

但以下情况可以不同：

1. baseline 导入自带其他 `deviceType`：
   - `client.rs:283-291`
2. 既有 `AccountState.device.device_type` 保存了其他值；
3. 直接使用 protocol crate 的调用方传入其他字符串。

official Profile 路径存在来源不一致：

- device ID 来自官方 Profile identity；
- device type 来自 daemon 字面量；
- 两者不是从同一设备记录读取。

### 进入协议包的位置

- `base_request` field 5：`wire.rs:31-38`
- manual auth field 9：`wire.rs:221`
- auto-auth field 10：`wire.rs:250`
- auto-auth field 19 再次重复：`wire.rs:253`
- sync request field 5：`wire.rs:314-324`

因此 QR、poll、push-login、manual auth、auto-auth、heartbeat 和许多 authenticated RPC 都会通过 `base_request` 带上该值；manual/auto auth 还会额外重复上报。

### 技术原因与影响

项目以官方 Linux 客户端协议为实现基准：

- `wire.rs:1`， “supported native profile”
- `crates/wechat-core/src/system_control.rs:1`， “Linux 4.1.13.26 system controls”

固定 Linux device type 与单一协议 profile 的设计一致，但与实际运行平台可能不一致。影响范围包括所有由 daemon 新建设备、且未导入其他 device type 的部署。

**无法证实：**服务器是否检查 device type 与实际平台、IP、TLS、连接特征或其他字段的一致性。

---

## 1.3 `client_version`

### 定义、赋值与校验

生成时固定赋值：

- `crates/wechat-protocol/src/client.rs:76`

```rust
client_version: -227271398
```

校验只接受该值：

- `client.rs:89-92`

```rust
ensure!(
    self.client_version == -227271398,
    "Unsupported native client version"
);
```

`DeviceProfile` 字段是公开的，外部代码可以构造其他值；baseline 导入也会解析 JSON 中的 `clientVersion`：

- `client.rs:286-291`

但随后校验会拒绝非固定值：

- baseline 校验：`client.rs:327`
- `AccountState::validate`：`client.rs:167-199`
- `LoginAttempt::validate_at`：`client.rs:423-428`

### 为什么拒绝其他值

源码没有注释把该数值映射到某个公开版本号。能确认的是：

- 错误信息为 `"Unsupported native client version"`；
- wire 模块描述为 “supported native profile”；
- system control 模块明确以 Linux 4.1.13.26 为基准。

**合理推断：**该值是项目唯一验证过的 Linux 客户端协议 profile 版本，校验是为了防止把其他版本与当前 wire 字段、加密和业务行为混用。

**无法证实：**

- 数值与某个官方发布版本号的一一对应关系；
- 服务器是否把该值单独作为识别信号；
- 其他版本是否在协议上兼容。

### 是否贯穿认证流程

`client_version` 只在 `base_request` field 4 编码一次：

- `wire.rs:37`

但 `base_request` 被广泛复用：

- QR 创建：`wire.rs:44`
- login poll：`wire.rs:77`
- manual auth：`wire.rs:217`
- auto-auth：`wire.rs:245`
- saved-device push-login：`wire.rs:275`
- heartbeat 和主要业务 RPC

因此它贯穿 QR、saved-device、manual auth、auto-auth/renewal、heartbeat 和长期运行请求。

---

## 1.4 `device_id`

### 生成算法与格式

生成代码：

- `crates/wechat-protocol/src/client.rs:70-79`

```rust
let bytes = crate::crypto::random::<16>()?;
let id = format!("l{}", hex::encode(bytes)).into_bytes()[..16].to_vec();
```

实际结果：

- 长度恒为 16 字节；
- 第一个字节恒为 ASCII `l`；
- 后 15 个字节为小写十六进制字符；
- 只保留约 60 bit 随机部分；
- 生成的 16 随机字节后半部分在截断时被丢弃。

新生成 ID 的格式确实是：

```text
^l[0-9a-f]{15}$
```

### 校验并不强制该格式

`validate()` 只检查长度：

- `client.rs:82-88`

不检查：

- 是否以 `l` 开头；
- 是否为小写十六进制；
- 是否为可打印 ASCII。

因此以下来源的 ID 不一定符合生成格式：

- official Profile identity；
- baseline 导入的 `deviceId`；
- 既有加密 `AccountState`；
- 直接构造 `DeviceProfile` 的库调用方。

Issue 对“新生成 ID 格式固定”的描述成立，但不能推导为所有部署的 device ID 都符合该正则。

### 保存与恢复

`device_id` 属于 `DeviceProfile`，随 `AccountState.device` 一起序列化保存：

- `AccountState`：`client.rs:128-147`
- `LoginAttempt.device`：`client.rs:334-337`

QR 路径：

- 优先读取 vault 中保存的 device record；
- 没有时才生成新 device；
- 生成后立即加密保存到 runtime key `"device"`；
- 已有 identity binding 时使用 Profile identity 前 16 字节；
- 保存 device 与 Profile identity 不一致时硬失败。

证据：

- `runtime.rs:1258-1284`

official Profile saved-device：

- 生成临时 `DeviceProfile` 后覆盖 ID；
- device type 仍为固定 Linux 字符串。

证据：

- `runtime.rs:1220-1245`

daemon state saved-device：

- 直接使用 `state.device`；
- `client.rs:667-683`

manual auth 完成：

- `reduce_auth` 把 attempt 的 device 克隆进新 `AccountState`；
- `client.rs:983-992`
- `client.rs:1067-1069`

renewal：

- `reduce_auth` 以 previous state 为基础克隆；
- device 不被服务器响应替换；
- `account_operations.rs:724-733`

重启：

- daemon 解密并校验既有 `AccountState` 后复用 device；
- 只要状态文件和 vault 未丢失，ID 不变。

Profile 恢复：

- 完整 identity device ID 允许更长；
- 请求只使用前 16 字节；
- identity 检查也比较前 16 字节。

### 何时会变化

正常不会变化：

- daemon 重启；
- session renewal；
- 使用既有 AccountState 的 saved-device 登录；
- 使用同一 vault device record 的 QR 重新登录；
- 使用同一 official Profile identity 的恢复。

可能变化：

- 删除 daemon 状态和 device record 后重新 QR 登录；
- 换用另一个 Profile；
- 导入另一份 baseline；
- managed Profile 被重新创建且没有既有 identity binding；
- 人工复制、替换或损坏状态后被迫新建账号状态。

这属于持久化机制问题，而不是协议字段每次随机生成的问题。

### 进入协议包的位置

`device_id` 在 `base_request` field 3 编码：

- `wire.rs:36`

manual/auto auth 的 AES 数据中没有再单独重复 device ID，但其 field 1 内嵌的 `base_request` 已经包含它。

---

## 1.5 交叉调用链

### QR 登录

```text
daemon config / DEFAULT_COMPUTER_NAME
+ vault device / Profile device ID / 新生成 DeviceProfile
→ start_profile_qr_login_async
→ wire::qr_request
   base_request: device_id + client_version + device_type
   field 4: computer_name
→ poll_request_at
   base_request
→ LoginAttempt 保存 device + computer_name
→ manual_auth
   base_request
   field 8: computer_name
   field 9: device_type
   field 11: 空
→ reduce_auth 克隆 attempt.device
→ AccountState 加密保存
```

### Saved-device 登录

```text
AccountState.device
或 Profile identity ID + 固定 device_type
→ wire::push_login
   base_request
   field 13: "en"
   不含 computer_name
→ poll_request_at
   base_request
→ LoginAttempt 保存 device + computer_name
→ manual_auth
   computer_name + device_type + 空 field 11
→ AccountState
```

### Renewal / auto-auth

```text
既有 AccountState.device
+ daemon 当前 computer_name
→ NativeClient::renew_session
→ wire::auto_auth
   base_request
   field 9: computer_name
   field 10: device_type
   field 11: "en"
   field 12: 空
   field 19: device_type
→ reduce_auth 克隆 previous state
→ device_id/type/version 保持不变
```

### Heartbeat 与业务请求

```text
AccountState.device
→ wire::base_request
→ heartbeat / contact / room / init contacts 等 RPC
```

Sync request 单独上报 `device_type`，不内嵌完整 `base_request`。

### 相互关联

这些字段不是孤立出现：

- `base_request` 把 device ID、client version、device type 绑定在几乎每个请求中；
- manual/auto auth 再次上报 computer name 和 device type；
- device ID 长期持久化，使同一部署的组合可跨重启关联；
- 多账号共享 daemon computer name、device type 和 client version，只靠 device ID 和账号凭证区分；
- official Profile 路径把官方 ID 与 daemon 生成的 type/version 组合在一起。

源码只能证明组合存在且进入协议包，不能证明服务器如何使用该组合。

---

# 二、`ClientCheckData` / `ClientCheckGetExtInfo`

## 2.1 Manual/auto auth 字段

### Manual auth

函数：

- `crates/wechat-protocol/src/wire.rs:185-228`
- `manual_auth(profile, computer_name, c3, c4, point, key_info)`

AES 数据字段：

| 字段 | 值 | 位置 |
|---|---|---|
| 1 | `base_request(profile, 0, 1)` | `wire.rs:217` |
| 2 | base auth 结构 | `wire.rs:218` |
| 5 | `0` | `wire.rs:219` |
| 8 | computer name | `wire.rs:220` |
| 9 | device type | `wire.rs:221` |
| 11 | 空字节 | `wire.rs:222` |
| 13 | `1000` | `wire.rs:223` |
| 19 | `b"0"` | `wire.rs:224` |
| 22 | `2` | `wire.rs:225` |

RSA 部分还有其他固定结构：

- field 5 空字节：`wire.rs:205` 附近
- `wt` field 1 空字节、field 4 buffer `[0]`：`wire.rs:209` 附近

`key_info` 非空时才加入 base auth field 5；为空时省略该字段。这与 field 11 恒为空不同。

### Auto auth

函数：

- `wire.rs:229-262`
- `auto_auth(state, point, computer_name)`

AES 数据字段：

| 字段 | 值 | 位置 |
|---|---|---|
| 1 | `base_request(state.device, uin, 12)` | `wire.rs:245` |
| 2 | base auth 结构 | `wire.rs:246` |
| 3 | `auto_auth_key` buffer | `wire.rs:247` |
| 6 | `0` | `wire.rs:248` |
| 9 | computer name，可空 | `wire.rs:249` |
| 10 | device type | `wire.rs:250` |
| 11 | `b"en"` | `wire.rs:251` |
| 12 | 空字节 | `wire.rs:252` |
| 19 | device type | `wire.rs:253` |

Push login 也有固定语言类字段：

- `wire.rs:281` 附近，field 13 为 `b"en"`

### 空字段是否真的进入 wire bytes

是。protobuf 编码器无条件写出 tag 和长度：

- `crates/wechat-protocol/src/protobuf.rs:55-57`

```rust
pub fn bytes(number: u32, value: &[u8]) -> Vec<u8> {
    [tag(number, 2), varint(value.len() as u64), value.to_vec()].concat()
}
```

因此空字段在协议数据中是“字段存在、长度为 0”，不是字段缺失。

这些数据之后还会经过协议加密封装。外部网络观察者看不到明文，但服务器解密后可见。

### 调用方与实际流程

Manual auth 调用链：

```text
start_profile_qr_login_with_cert / start_saved_login_async
→ poll_login_notification_async
→ complete_login_async
→ LoginAttempt::manual_auth_request
→ wire::manual_auth
→ prelogin exchange
```

证据：

- `client.rs:606-665`
- `client.rs:711-793`
- `client.rs:854-906`
- `client.rs:949-999`
- `client.rs:446-460`

Auto auth 调用链：

```text
renew_session_once / scheduled renewal
→ NativeClient::renew_session
→ wire::auto_auth
→ account exchange
→ reduce_auth
```

证据：

- `account_operations.rs:677-738`
- `account_operations.rs:685-702`
- `crates/wechat-core/src/session_auth.rs:257-332`
- `crates/wechat-core/src/session_renewal.rs:271-365`

项目实际支持的认证流程只有 QR、saved-device 和 auto-auth renewal。空字段位于这三类流程最终汇聚的两个编码函数中，没有发现另一条带完整校验载荷的备用认证路径。

### 字段语义边界

仓库代码只按 protobuf 编号编码，没有把 manual field 11、auto field 11/12 命名为 `SoftType` 或 `ClientCheckData`。

因此：

**源码事实：**

- manual field 11 为零长度；
- auto field 11 固定 `b"en"`；
- auto field 12 为零长度；
- 三者都进入实际认证包。

**合理推断：**

- auto field 11 的 `en` 更像语言字段；
- manual field 11 与 auto field 12 形成编号错位一格的对应关系；
- 若官方客户端在对应位置填入环境校验数据，本项目恒为空会形成可区分特征。

**无法证实：**

- 字段的官方名称；
- 官方客户端在相同流程中应填入什么；
- 服务器是否检查；
- 检查结果是否影响设备信任、session 寿命或账号限制。

不能仅凭字段为空就推断服务器一定封禁。空字段也可能表示可选、不适用或由其他字段替代。

本报告不提供构造校验载荷的方法。

---

## 2.2 `ClientCheckGetExtInfo` 解析与分类

### 分类定义

文件：

- `crates/wechat-core/src/system_control.rs`

文件头明确说明其范围：

- `system_control.rs:1`

```rust
//! Narrow Linux 4.1.13.26 system controls without a local profile effect.
```

枚举：

- `system_control.rs:7-13`

```rust
pub(super) enum NoLocalEffectSystem {
    ClientCheckWithoutHandler,
    ...
}
```

classification 字符串：

- `system_control.rs:15-23`

```rust
Self::ClientCheckWithoutHandler => "client_check_without_handler",
```

注释说明这些形式没有 handler，调用方还会跳过普通消息投影：

- `system_control.rs:134-138`

### 解析函数

函数：

- `parse_no_local_effect_system`
- `system_control.rs:139-270`

通用前置条件：

- message type 为 10002；
- own username、from、to 都是合法 identity；
- created_at 非零；
- content 是 UTF-8 XML；
- XML 不超过 1 MiB；
- 禁止 DTD；
- 节点数不超过 4096；
- 不允许 namespace、comment、processing instruction。

证据：

- `system_control.rs:143-198`

`ClientCheckGetExtInfo` 分支：

- `system_control.rs:216-226`

匹配条件：

- root 为 `sysmsg`；
- root 只有一个 `type` 属性；
- 只有一个子元素，且子元素名与 type 相同；
- `message.from == "weixin"`；
- `message.to == own_username`；
- `message.peer == "weixin"`；
- `!message.outgoing`；
- 子字段恰好为 `ReportContext`、`Basic`、`Cellular`，且均为 leaf。

`exact_fields` 位于：

- `system_control.rs:108-132`

解析函数只读取字段形状，不消费 `ReportContext`、`Basic`、`Cellular` 的值来构造响应。

### 消费方

消费方位于：

- `crates/wechat-core/src/sync_commands.rs:148-220`
- `apply_message_controls`

命中后：

- `sync_commands.rs:209-219`

```rust
if let Some(control) = crate::runtime::system_control::parse_no_local_effect_system(
    &message,
    &state.own_username,
) {
    self.retain_control_raw(account, command, receipt)?;
    self.count_sync(crate::SyncWork::ControlObserved {
        projection: crate::ControlProjection::NoLocalEffect,
        classification: control.classification(),
    });
    self.store.put_runtime(account, receipt, b"1")?;
    return Ok(None);
}
```

实际行为：

1. 原始 sync command 被加密保留；
2. 内存 sync count 增加，classification 为 `client_check_without_handler`；
3. receipt 标记为已处理；
4. 返回 `None`，不保存为普通消息；
5. sync cursor 可以继续推进；
6. 不发送协议应答；
7. 不触发异步 handler；
8. 不改变 session 状态机。

在已检查的 system message 分发路径中，没有发现其他 handler、异步处理或间接响应机制。

### 形状不匹配时

若 XML 形状不完全匹配，`parse_no_local_effect_system` 返回 `None`。消息随后继续经过其他 control 判断，最终因 type 10002 不在普通消息类型列表中进入 unsupported blocker 路径。

相关代码：

- `crates/wechat-core/src/sync_projection.rs:115-220`，`message_blocker`
- `sync_projection.rs:184`，明确识别 `ClientCheckGetExtInfo` system kind
- `sync_projection.rs:517-548`，`skip_unsupported_command`

该路径会：

- 加密保留原始 command；
- 保存 skipped-control 标签；
- 增加 sync count；
- 标记 receipt 已处理；
- 同样不发送协议应答。

因此无论精确匹配还是形状不匹配，当前实现都不回包；区别只在本地分类和留存标签。

### 可观测性缺口

精确匹配路径只有：

- 加密保留的原始 command；
- 内存中的 loop count；
- receipt 已处理标记。

没有发现把 `client_check_without_handler` 写入 account event store 或 `daemon.log` 的代码。计数是内存状态，进程重启后丢失。

这意味着长期运行后，很难从普通日志还原：

- 服务器下发过多少次该消息；
- 每次下发的时间；
- 与后续 `-13` 的时间关系；
- 不同账号之间的同步性。

原始 command 虽被保留，但需要专门的 store 检查才能取证，不是面向用户的事件时间线。

### 兼容性风险

**源码事实：**

- 消息被识别；
- 不产生本地状态变化；
- 不发送协议应答；
- 连接继续运行；
- sync cursor 推进。

**合理推断：**

- 若服务器下发该消息后期望客户端回包，无应答可能被记录为客户端能力缺失；
- 与空认证字段叠加时，服务器侧画像更完整。

**无法证实：**

- 该消息是否真的是风控探针；
- 官方 Linux 客户端是否回包；
- 回包时限和内容；
- 无应答是否降低信任、缩短 session 或触发限制。

缺少的证据包括官方客户端在相同版本、相同账号状态下的协议记录，以及服务器侧判定规则。本报告不构造或猜测应答载荷。

---

# 三、`push -13`、`renewal -100`、logout 与自动重连

## 3.1 `-13` 的分类边界

类型化错误定义：

- `crates/wechat-protocol/src/errors.rs:153-163`

```rust
pub struct ServiceRejected {
    pub service: Service,
    pub code: i32,
}

pub const SESSION_REJECTED: i32 = -13;
```

`is_session_rejected` 不只看 code，还要求 service boundary 在允许列表中：

- `errors.rs:193-225`

包括：

- `NativeEnvelope`
- `Heartbeat`
- `Sync`
- `Contact`
- `ContactSync`
- `Room`
- `SavedDeviceLogin`
- `AccountAuthentication`
- `AutomaticAuthentication`
- 以及其他 session 相关 service。

同一 code 来自 CDN 等其他 boundary 时，不算 session rejected。

统一判断入口：

- `errors.rs:264-271`
- `crates/wechat-core/src/runtime.rs:469-471`

```rust
fn auth_rejected(error: &anyhow::Error) -> bool {
    wechat_protocol::is_session_rejected(error)
}
```

saved-device trust rejected 还包括特定 `-2017`：

- `runtime.rs:472-477`

错误字符串中出现 `-13` 不算 session rejected，必须是类型化 `ServiceRejected` 或 OpenIM 同类错误。相关测试位于：

- `errors.rs:345-375`

因此 push 路径出现结构化 `serviceCode: -13` 时，进入 renewal/local-logout 路径是源码预期行为，不是普通断线重连。

源码注释对 `-13` 的理解是：session lapsed 或另一台设备接管账号：

- `crates/wechat-core/src/session_auth.rs:248-256`

这只是项目对服务器行为的理解。仅凭 `-13` 不能区分正常过期、另一台电脑登录、服务器主动撤销、账号安全限制或其他策略。

## 3.2 Push 如何进入该路径

Push worker 准入条件：

- `crates/wechat-core/src/push.rs:20-29`
- `push_allowed`

要求：

- Core 未 stopping；
- `desired == "connected"`；
- 没有 `logged-out`；
- `validated-generation` 等于当前进程 generation。

Push worker 主循环：

- `push.rs:80-113`
- `start_push_worker`

Push session：

- `push.rs:115-196`
- `push_session`
- `push_session_active`

建立连接后依次进行：

1. push connection；
2. initial heartbeat；
3. catch-up sync drain；
4. OpenIM sync；
5. contact sync；
6. clawbot sync；
7. 标记 ready；
8. 长连接 heartbeat 和通知等待。

统一 session fence 入口：

- `crates/wechat-core/src/session_auth.rs:187-228`
- `fenced_request`

当 push、heartbeat、sync 或普通 session request 返回类型化 `-13` 时，错误传播到 `logout_rejected_session`：

- `session_auth.rs:386-446`

## 3.3 Renewal 的一次机会与防循环

函数：

- `renew_session_once`
- `session_auth.rs:257-332`

机制：

1. 检查当前 session 是否已经是 renewal 产生、且同类请求尚未被接受的 unproven session；
2. 若是，返回 `AlreadyRenewed`，不再 renewal；
3. 否则读取当前 state；
4. 使用 daemon 当前 computer name 调用 upstream `renew_session`；
5. upstream 最终构造 `wire::auto_auth`；
6. 成功后保存新 state；
7. 记录 unproven source；
8. 写入 `account.connection` renewed event；
9. 更新 scheduled renewal 的 issued time。

Renewal 成功事件：

- `session_auth.rs:300-315`

Renewal 失败分类：

- `session_auth.rs:320-330`

```rust
Err(error) => match ServiceRejected::find(&error) {
    Some(rejected) => Renewal {
        outcome: RenewalOutcome::Rejected,
        service_code: Some(rejected.code),
    },
    None if NativeRequestNotSubmitted => NotSent,
    None => Failed,
}
```

因此 `-100` 不是特殊分支，而是任意 renewal `ServiceRejected.code` 被原样记录。

事件结构定义中，项目注释甚至把 `-100` 写成示例：

- `crates/wechat-core/src/event_payloads.rs:330-347`

```rust
/// WeChat answered the renewal with a service code, such as `-100` after
/// another device took the account over.
Rejected,
```

这是项目对该 code 的经验解释，不是服务器语义证明。

## 3.4 为什么 renewal `-100` 后 logout

函数：

- `logout_rejected_session`
- `session_auth.rs:386-446`

流程：

1. 若不是 `authentication_required`，直接返回；
2. 获取 account lock；
3. 复核 `desired == "connected"`；
4. 复核 session fence 仍是被拒 session；
5. 若是服务器拒绝，调用一次 `renew_session_once`；
6. 若 renewal `Accepted`，不 logout；
7. 若 renewal `NotSent`，不 logout，因为请求从未发出；
8. 若 desired 或 fence 已变化，不 logout；
9. 其他情况，包括 renewal `Rejected`、`Failed`、`AlreadyRenewed`，执行 `logout_local`；
10. 写入 `account.connection` auth_required event。

因此准确表述是：

> 在 push/session 已收到 `-13` 的被动恢复路径中，renewal 返回 `-100` 会使本次恢复失败，并触发本地 logout。

不能笼统说所有 renewal `-100` 都必然 logout。

## 3.5 定时 renewal 的不同处理

定时 renewal 定义：

- `crates/wechat-core/src/session_renewal.rs:13-24`

默认值：

- 间隔 24 小时；
- 最小间隔 5 分钟；
- 首次失败后 10 分钟重试；
- 翻倍至最长 6 小时；
- busy 时 60 秒后复查。

执行函数：

- `session_renewal.rs:271-365`
- `renew_session_if_due`

定时 renewal 被拒绝时：

- 不 logout；
- 账号保持 signed-in；
- 保存 failures 和 retry_at；
- 按退避重试；
- 通过 `eprintln!` 写进程日志。

证据：

- `session_renewal.rs:339-365`
- `session_renewal.rs:244-267`

注释明确说明理由：定时 renewal 被拒绝不能证明 session 已失效；只有实际请求被拒绝才进入 renewal 或 sign-out 路径。

这意味着在 session 尚未收到 `-13` 时，定时 renewal 仍可能周期性发送 auto-auth。默认频率不高，但配置最小间隔为 5 分钟，失败退避最长 6 小时。

## 3.6 本地 logout 的实际效果

函数：

- `logout_local`
- `session_auth.rs:334-359`

行为：

- 失效 sticker metadata；
- disconnect；
- 创建 logout operation；
- 写入 logout epoch；
- 标记本地 logged-out；
- 保留保存凭证、Profile 和历史；
- 不向微信发送远程 logout。

注释原文含义是：只在本 daemon 登出，保存凭证、Profile 和历史保留，微信不被通知。

saved-device trust 是否被服务器撤销仍是 `unverified`：

- `crates/wechat-core/src/logout.rs:1-29`

## 3.7 Logout 后是否继续自动登录或重连

正常路径不会。

Push：

- `push_allowed` 检查 `desired`、`logged-out` 和 generation；
- `push.rs:20-29`
- worker 不满足条件时只 sleep，不建立连接：
  - `push.rs:105-113`

Worker：

- `crates/wechat-core/src/worker_loop.rs:105-168`
- desired 不是 connected 时不 tick、不 heartbeat；
- scheduled renewal 也在该检查之后。

定时 renewal：

- `wants_connection` 检查 desired；
- `session_renewal.rs:367-370`
- session fence 读取失败且为 auth required 时等待，不 renewal。

QR 登录：

- daemon 不会因 logout 自行创建 QR operation；
- 需要用户或外部调用方显式 login。

例外和边界：

1. **Renewal 未提交**：不 logout，push/worker 可能按普通连接失败退避。
2. **定时 renewal 被拒绝**：不 logout，继续保持连接并退避重试 renewal。
3. **外部自动化**：UI、CLI、OpenClaw、watchdog 或脚本显式调用 login/connect 时，daemon 会执行新登录。
4. **其他实例或复制凭证**：本地锁不协调另一台机器、容器、复制 Profile 或官方客户端。
5. **在途请求**：logout 前已提交的请求无法撤回；fence 只能阻止旧结果写回本地。

## 3.8 事件持久化与 `daemon.log`

### 结构化事件

事件类型定义：

- `crates/wechat-core/src/event_payloads.rs:319-386`

包括：

- `ConnectionState::Renewed`
- `ConnectionState::AuthRequired`
- `ConnectionState::ConnectionUnavailable`
- `RenewalOutcome::{Accepted,Rejected,Failed,NotSent,AlreadyRenewed}`
- `RenewalReport { outcome, service_code }`
- `AccountConnectionEvent { authentication, renewal, service_code, source, state }`

Renewal 成功事件写入：

- `session_auth.rs:300-315`

Logout 后事件写入：

- `session_auth.rs:421-438`

事件包含：

- `authentication: "logged_out"`
- `renewal.outcome`
- `renewal.serviceCode`
- `serviceCode: -13`
- `source`
- `state: "auth_required"`

这是 daemon store 的结构化 account event，不是普通文本日志。

Push reconnecting 事件按分钟去重：

- `push.rs:91-104`

Worker failure 事件也按分钟去重：

- `worker_loop.rs:143-168`

因此长期频率信息会丢失，事件流适合还原关键状态转换，不适合精确统计每次重连。

### `daemon.log`

CLI daemon 以 append 方式打开日志文件，并把后台进程 stdout/stderr 重定向进去：

- `crates/wx/src/daemon.rs:294-299`
- `daemon.rs:434`
- `daemon.rs:463`
- `daemon.rs:554`

`wx daemon logs` 读取该文件。

它不是 account event store 的镜像。结构化事件是否同时输出到 stderr，取决于具体调用点：

- scheduled renewal 失败有 `eprintln!`；
- `logout_rejected_session` 本身只写 store event，没有发现对应 `eprintln!`；
- push reconnecting 只写 store event。

不同部署的日志位置也不同：

- `wx daemon start`：本地 `daemon.log`；
- 前台 `wx serve`：终端 stdout/stderr；
- systemd：journal；
- Docker：容器 stdout/stderr；
- Desktop hub：桌面应用管理的进程输出。

在已检查的 daemon 启动代码中未发现 `daemon.log` 轮转逻辑。它以 append 打开，长期运行可能无限增长；account event store 则有保留上限和清理策略。两者保留策略不同，取证时必须同时检查。

---

# 四、问题之间的技术关联

## 4.1 固定特征不是孤立问题

默认部署的认证和长期运行请求同时包含：

- computer name；
- device type；
- client version；
- 长期持久化的 device ID；
- manual/auto auth 空字段；
- 固定 `en`；
- ClientCheck 无应答。

`base_request` 是共同入口，使 device ID、version、type 在 QR、poll、push-login、manual auth、auto-auth、heartbeat 和业务 RPC 中反复绑定。

因此只讨论单个字段会低估组合的一致性；但组合存在仍不等于已证明服务器判定逻辑。

## 4.2 第一轮稳定性问题会放大协议暴露面

第一轮发现的问题与本轮问题存在叠加关系：

1. Push 短命连接退避重置为 1 秒，可能重复 handshake、heartbeat 和 catch-up sync。
2. NOOP 回复已到达但未读取时误判超时，会制造不必要的断线重连。
3. ticket cache miss 无 single-flight，invalidate 无 generation 校验，可能重复 handshake。
4. push 初始化期间长、短 heartbeat 重叠。
5. 登录准入不保留账号锁、不等待在途请求，可能让新旧 session 请求交叠。
6. Profile saved login 失败时不回退 daemon state，可能不必要地进入 QR。
7. worker 监督缺失、wake 绕过退避，可能改变实际请求频率。
8. 定时 renewal 默认 24 小时一次，但在 session 未被拒绝时持续发送 auto-auth。

这些问题本身是本地稳定性问题。若服务器确实记录协议特征，异常重连和重复认证会增加暴露次数；但该因果链仍缺少服务器侧证据。

## 4.3 Logout 后的本地行为相对保守

`-13` 后只 renewal 一次，失败后本地 logout 并停止自动重连。这一点降低了拒绝后继续反复认证的风险。

主要剩余风险不是 daemon 在 logout 后自行反复登录，而是：

- 外部 watchdog 或插件反复显式登录；
- 多实例、复制凭证或官方客户端并行；
- 定时 renewal 在 `-13` 前持续重试；
- 用户在限制期间反复扫码；
- 事件与文本日志分离，事后难以还原完整时间线；
- README 风险提示位置靠后且过于通用。

README 顶部仍以“无需运行官方微信”为主要卖点，文末才说明微信可能限制非官方客户端账号。没有 Issue 所述事件的顶部警告。

---

# 五、风险、影响范围与修复建议

以下建议只涉及风险告知、 fail-closed、稳定性、可观测性和停止使用，不涉及修改指纹、伪造官方身份或构造校验载荷。

## 5.1 立即风险控制

1. 在 README、README.zh-CN、安装文档和 Desktop 首次登录界面顶部加入明确警告：
   - 当前存在多用户同步限制报告；
   - 不建议用于主力或重要账号；
   - 已收到限制时停止登录、保活和自动重连；
   - 不要反复扫码。
2. 对已登录账号提供明确的停用指引：
   - 停止 daemon、watchdog、开机自启和外部自动登录；
   - 保留 account events 和 daemon 日志；
   - 不要删除 Profile 和凭证，以便事后取证。
3. 在维护者确认协议兼容性前，考虑默认关闭 scheduled renewal，或至少在首次启用时明确告知其会周期性发送 auto-auth。现有配置已支持 `sessionRenewalSeconds = 0` 关闭。

## 5.2 稳定性修复

第一批稳定性补丁仍有价值，但不应被宣传为降低账号限制风险的保证：

1. Push session-lifetime-aware backoff、jitter 和 circuit breaker；
2. NOOP 超时前先 drain 已到达帧，或使用 dedicated reader task；
3. ticket handshake single-flight 和 generation-based compare-and-clear；
4. push connecting/catching-up 状态抑制或合并 polling heartbeat；
5. heartbeat single-flight；
6. 登录准入保留账号锁或有界排队，deadline 包含排队时间，并等待在途 session 请求；
7. Profile saved login 本地损坏时，在区分本地不兼容与服务器拒绝后，回退一致的 daemon state；
8. worker/push task 监督、panic 检测和可重试启动；
9. wake 不绕过 worker error backoff；
10. Client/CLI 登录 idempotency 跨窗口、跨进程一致。

这些修复减少不必要的重连、重复认证和状态竞态，但不改变固定协议特征。

## 5.3 协议兼容性处理

1. 明确记录当前实现只支持单一 Linux 协议 profile；
2. 在文档中披露：
   - 默认 computer name；
   - device type 与实际平台可能不一致；
   - client version 固定；
   - manual/auto auth 存在未实现字段；
   - `ClientCheckGetExtInfo` 当前无应答。
3. 不要在没有官方协议证据时猜测或构造校验字段。
4. 若维护者无法确认兼容性，应考虑 fail-closed：
   - 拒绝在重要账号场景继续登录；
   - 或把功能标记为实验性；
   - 或要求用户明确确认风险后才启用自动 renewal 和长期保活。

## 5.4 可观测性修复

1. 把 `ClientCheckGetExtInfo` 命中写入结构化 account event，至少包含：
   - 时间；
   - classification；
   - 是否精确匹配；
   - receipt；
   - 不记录 `ReportContext` 等原始内容。
2. 把 push reconnect、worker failure 的去重事件与原始计数分开保存，避免分钟级去重丢失频率。
3. 在 `logout_rejected_session` 同时写结构化事件和简短文本日志，包含 source、service code、renewal outcome，不记录凭证。
4. 为 `daemon.log` 增加轮转和保留上限。
5. 提供只读诊断导出，汇总：
   - 最近一次登录方式；
   - computer name 是否为默认值；
   - device type/version；
   - 最近 `-13`、renewal outcome 和 service code；
   - ClientCheck 命中次数；
   - scheduled renewal 是否启用。
6. 诊断导出不得包含 `auto_auth_key`、`key_info`、session key、cookie 或数据库密码。

## 5.5 测试建议

使用合成数据和 mock upstream，不操作真实账号：

1. repeated ready-then-immediate-disconnect；
2. NOOP reply 已到达但读取延迟超过 15 秒；
3. concurrent ticket cache miss；
4. push 初始化与 worker tick 重叠；
5. login during in-flight old-session request；
6. corrupt Profile saved login with usable daemon state；
7. `ClientCheckGetExtInfo` 精确匹配、形状不匹配和事件持久化；
8. push `-13` 后 renewal 分别返回 Accepted、Rejected、Failed、NotSent、AlreadyRenewed；
9. 定时 renewal 被拒绝时不 logout 且退避正确；
10. logout 后 push、worker、scheduled renewal 均不继续；
11. 外部显式 login 与 logout fence 的竞态；
12. protobuf 零长度字段编码形态的 golden test。

---

# 六、分类结论

## 稳定性问题

- Push 短命连接 1 秒重连循环；
- NOOP 误判超时；
- ticket handshake 竞态；
- heartbeat 重叠；
- 登录准入和在途请求竞态；
- Profile saved login 不回退；
- worker 监督缺失；
- wake 绕过退避；
- 登录 idempotency 缺口；
- ClientCheck 和重连事件可观测性不足；
- `daemon.log` 无轮转。

## 协议兼容性问题

- 默认 computer name 为项目名；
- daemon 新建设备全平台上报 Linux x86_64 device type；
- `client_version` 固定在单一协议 profile；
- 新生成 device ID 格式高度一致；
- manual/auto auth 存在零长度字段和固定 `en`；
- `ClientCheckGetExtInfo` 无协议应答；
- official Profile device ID 与 daemon device type 来源不一致；
- Profile 完整 device ID 超过 16 字节时只使用前 16 字节；
- computer name 配置是 daemon 级，多账号共享。

## 尚无法确认的服务端风控问题

- 服务器是否组合检查上述字段；
- `ClientCheckData/SoftType` 的确切语义和检查方式；
- 探针无应答是否降低信任或触发限制；
- `-13`、`-100` 的确切服务器语义；
- 同步限制是否针对该项目协议特征批量执行；
- 历史登录是否留下可被后续处理的风险标记；
- 修改任一单项特征是否改变风险。

缺少的证据包括服务器侧判定规则、官方客户端同版本协议记录、受影响账号的完整事件时间线，以及未受影响账号的对照数据。没有这些证据，不能把用户报告直接写成已证实的封禁原因，也不能编造风控阈值或参数。

## 最终判断

Issue #1610 对源码现状的描述总体准确，少数细节需要修正：computer name 已可配置、saved-device push 本身不带 computer name、`runtime.rs:3026` 是测试代码、client version 十六进制写错、device ID 格式只适用于新生成 ID、ClientCheck 本地并非完全无记录。

第一轮分析遗漏了固定协议特征组合、空认证字段、ClientCheck 无应答和 README 风险提示不足。结合 Issue 的同步用户报告，继续在真实重要账号上登录、保活或自动重连的风险为高。第一批稳定性补丁可以减少异常重连和重复认证，但不能证明或保证账号安全。
