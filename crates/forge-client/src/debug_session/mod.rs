//! 远程求助会话（docs/design/36）——**求助方与协助方共用的协议与加密层**。
//!
//! 求助方在观察台点"发起求助"或跑 `forge debug connect`，拿到一段求助文本；同事把它交给
//! 自己的 AI，AI 用 `forge debug info <码>` / `forge debug exec <码> -- '<命令>'` 在求助方
//! 机器上逐条执行诊断命令。数据经 manager 的 WebSocket 中继，**端到端加密，manager 看不到
//! 内容**。设计前提见文档 §二（九条），其中 P1（必须经 manager 转发）与 P6（端到端加密）
//! 决定了本模块的形态。
//!
//! # 分层
//!
//! | 文件 | 内容 | 与传输的关系 |
//! |---|---|---|
//! | [`code`] | 配对码（6 位 sid + 25 位密钥） | 无关 |
//! | [`crypto`] | 派生、按连接的加解密、nonce 计数器 | 无关 |
//! | [`frame`] | 线上帧与明文帧的编解码 | 无关（只管字节） |
//! | [`executor`] | 在求助方机器上跑一条命令（进程组/超时/截断） | 无关（不看帧） |
//! | [`audit`] | 求助方本机的 jsonl 审计日志 | 无关 |
//! | [`transport`] | WS 连接、保活、地址推导 | **传输层** |
//! | [`host`] | 求助方：会话、连接管理、事件 | 用 transport |
//! | [`joiner`] | 协助方：`info` / `exec` 的客户端 | 用 transport |
//! | [`join_store`] | 协助方本机缓存的 joinerToken | 无关 |
//! | [`sessions`] | daemon 侧的会话管理器（一台机器一个会话） | 用 host |
//! | [`text`] | 求助文本与风险提示（网页与 CLI 共用一份） | 无关 |
//!
//! 前三者**不碰网络**，所以它们的测试不需要中继、不需要 manager、不依赖时序——最容易
//! 写错又最不容易被发现的那部分（密钥派生、nonce 计数、帧边界）全部落在这一层里，
//! 而且是纯函数式的。`executor` / `audit` 同理（碰的是进程与文件，不是网络）。
//!
//! ⚠️ **`crypto` 里那条"每个连接一对新密钥"是正确性前提，不是加固**——共用密钥会让
//! 两个连接在同一个 nonce 上加密不同明文。改这个模块之前先读 `crypto` 的模块头。
//!
//! ⚠️ **`host` 里那条"每个 connId 现场构造一个 `ConnCrypto`、不按 sid 缓存"是同一条
//! 前提的落地形态**：`ConnCrypto` 一旦按会话缓存复用，nonce 就会跨连接复用，而 `crypto`
//! 那几条测试**全部照样绿**（它们只跨单个构造，测不到"谁在缓存"这一层）。见 `host` 的
//! 模块头"为什么没有一个会话级的 ConnCrypto 字段"。

pub mod audit;
pub mod code;
pub mod crypto;
pub mod executor;
pub mod frame;
pub mod host;
pub mod join_store;
pub mod joiner;
pub mod sessions;
pub mod text;
pub mod transport;
