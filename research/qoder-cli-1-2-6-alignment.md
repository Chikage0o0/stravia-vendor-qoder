# Qoder CLI 1.2.6：两区隔离对照（2026-12-26）

本次比较 Linux amd64 standalone 与插件原基线 1.1.112。两区抓到的推理头只变了 `Cosy-Version`，但正文和模型目录请求有变化。**未连接业务上游**，不能据此判断真实账号、模型可用性或线上门控。

## 产物与边界

| 区域 | 官方主线 | `published_at` (UTC) | 归档 |
|---|---|---|---|
| CN | [manifest](https://static.qoder.com.cn/qoder-cli-cn/channels/manifest.json) | 2026-12-25 13:12:09.679 | `qoderclicn-linux-x64.tar.gz` |
| Global | [manifest](https://qoder-ide.oss-accelerate.aliyuncs.com/qodercli/channels/manifest.json) | 2026-12-25 13:12:02.694 | `qodercli-linux-x64.tar.gz` |

两份主线清单分别与各自 `channels/1.2.6/manifest.json` 一致。按清单校验归档 SHA-256，提取后核对可执行文件 SHA-256 和 `--version`，摘要及命令见 [README](../README.md) 和 `scripts/capture_official_cli.py`。不以 npm 或另一地区的包代替。除公开静态发布物外，所有 CLI 交互都在独立 user/mount/network namespace 中运行，只有 loopback、临时 HOME/XDG/APPDATA、进程级 CA 和合成账号。无系统配置变更，未使用生产凭据。

## A：启动、目录、单轮流式

- 每区两个独立 PTY、各自完成登录。模拟 `/api/v1/deviceToken/poll`、`/api/v1/userinfo`、模型列表和 SSE。轮询与用户信息在区域推理域；插件仍使用既有 OpenAPI 授权边界，本次不迁移认证。`GET /algo/api/v2/model/list` **无查询串**，移除旧 `?Encode=1`，继续按不含 `/algo` 的路径签名，使用 `Accept-Encoding: identity`。仅验证合成 `assistant` 桶，不推断账号目录。
- 用固定提示标记和非空工具列表共同选择主请求；带标记的辅助请求不计入。`POST /algo/api/v2/service/pro/sse/agent_chat_generation` 仍含 `FetchKeys=llm_model_result`、`AgentId=agent_common`、`Encode=1`，正文仍为 Qoder 的换段与字母表编码 JSON。HTTP/1.1、`Content-Length`，非 chunked；Global 仍带 `X-Qoder-Region: 2`。头名顺序见 `tests/fixtures/qoder-cli{,-global}{,.repeat}.json`，动态值只保留占位符。
- 运行时仍为 Bun 1.4.4、Node 兼容版本 26.3.0。Fetch UA `Bun/1.4.4`，`Cosy-Version` 和 `business.version` 变为 `1.2.6`。实测 `Cosy-MachineType: 5`，机器令牌等于合成机器 ID，无 `Cosy-MachineCode`。显式 OpenAPI UA 由插件版本常量生成，非本次登录路径的实测 UA。
- 关闭服务端 TLS 1.3 票据，每次从同一连接记录 ClientHello 和头序。与各自旧样本逐字段比对：17 个套件、13 个扩展及顺序、扩展长度、签名算法、版本、组、key share 组和长度、点格式、PSK 模式、ALPN `http/1.1` 均未变，无 padding。JA3 不变，JA4 `t13d1713h1_5b57614c22b0_7f527383e249`。仅变更 `source`，保留 `qoder-cli` revision 3。比较不含随机数、会话 ID 或临时公钥本身。

## B：两次并行 Read

在同一 SSE delta 返回 `reasoning_content`、文本与两个带流式 `index` 的 Read，让 CLI 读取隔离目录的 `a.txt`、`b.txt`。两区均收到同一轮的两项结果，未执行写工具。`qoder_cli_1_2_6_parallel_tools.json` 仅投影续接消息、参数及阶段；文件路径替换为 `<workspace>`，工具正文只保留合成文件的 alpha/beta 标记，省略 CLI 行号等装饰。`qoder_cli_1_2_6_reasoning_tools.json` 为其中的助手消息。历史 `1_1_75` 夹具保留作反序、错误结果等合成对照，不冒充新录制。

- 与发布物内嵌 JS 的 `dh`、`SI`、`wI`、`MG`、`TG`、`kI` 对照：用户文本为 `content` 块数组，助手正文为字符串，含图片时才同时保留 `contents`。助手保留 `reasoning_content` 与 `reasoning_item`；回传的 `tool_calls` **无 `index`**。声明仍为 `type: function` 及 `name/description/parameters`，不复制 CLI 自带的 37 个工具。自动缓存标记从首轮末尾用户块转至最后一条工具消息；工具续接 `business.stage=processing`，下一用户提示恢复 `start`。
- `EI`、`jp` 和目录解析 `q$`：普通 `assistant` 桶中模拟 `max_output_tokens=8192`，实发默认 `max_tokens=64000`；显式请求上限优先。两次目录设定 `max_input_tokens=128000/96000`，`parameters.context_length` 随之为 `128000/96000`。插件也接受目录默认窗口和 `context_config` 默认档；目录展示上限与请求默认值分开。官方 `auto` 在合成目录未声明或关闭推理时仍观察到 `is_reasoning=true`，没有据此强制覆盖所有模型；插件根据目录能力及有效思考档位投影，不猜测线上自动路由。未验证企业 BYOK、实际模型列表或自定义模型。

## C：续接、分支与回退编辑

临时探针在隔离目录内只比较会话、请求组、机器标识的相等关系，输出局部序号，重启沿用同一个合成 HOME。`qoder_cli_1_2_6_body_cases.json` 按实验分别编号，记录角色、推理行数和阶段，不含实际 ID、提示或系统正文。

| 操作 | 观察 |
|---|---|
| Global 退出后 `--continue`，再退出并 `--continue --fork-session` | 前者沿用会话，后者换会话；保留共同前缀中的工具与推理 |
| CN `/branch`，再 `/rewind` 选分支最后一个问题并编辑提交 | 分支换会话，回退在分支内沿用会话，旧答案被裁掉 |
| 两区 `/rewind` 选第一个问题并编辑重发 | 仍为原会话，新请求组，`is_retry=false`；只余 system/user，无旧推理、调用或结果 |

每次工具续接沿用提示组，`request_set_id == business.id`，`request_id == chat_record_id`；同一实验内机器标识保持不变。实际测试的是交互回退后修改输入，不是独立 `--retry` 开关；`rollback` 是版本回滚，未执行。插件只序列化宿主传入的历史，不自行重放被裁掉的推理。

## SDK 与宿主轨迹轮换

`54ffea6ce` 的 `ProviderSnapshot.operation_metadata` 是键值表，不是三个专有 WIT 字段。`stravia-vendor-common/src/common.rs` 只有 `session_affinity(&ProviderSnapshot) -> Option<&str>`，旧宿主未注入轨迹世代和执行种子。对照 StraviaPlatform `16f6efc09`：`stravia-core/src/plugin/trajectory.rs` 负责派生和注入；common 新增 `trajectory_epoch(&ProviderSnapshot) -> u64`（缺失或非法为 0）及 `execution_session_id(&ProviderSnapshot) -> Option<&str>`（校验规范小写 UUID）。两个版本间 SDK `wit/` 目录无差异，不代表 Rust 接口或整个运行时兼容。

保持 `Cargo.toml`、`Cargo.lock` 固定，直接读取 `operation_metadata`。CLI 的交互分支不等于宿主切换连接：宿主负责 A→B→A 时逐次递增世代并派生新种子。插件在世代缺省或为 0 时沿用完整 `client_conversation_id` 与 `qoder-session-v1\0` 的原映射，在世代 ≥ 1 时将规范小写 UUID `execution_session_id` 交给同一 `native_id` 编码器，不直接发送种子。与新版 common 的缺省处理不同，显式非法世代或切换后种子缺失、非法时，每次请求新建随机 v4，不复用原会话。`user_prompt_id` 保持独立。离线 Wasm 契约用合成元数据覆盖以上分支；未注入新键的旧宿主不能主动触发轮换。部署需重新构建导入 Wasm，重新同步目录才能获得新的默认窗口与推理能力元数据。
