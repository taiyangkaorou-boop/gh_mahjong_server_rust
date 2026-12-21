# 1. 项目说明（Project Overview）

本项目（目标仓库：`https://github.com/taiyangkaorou-boop/gh_mahjong_server_rust`）基于原有仓库 `https://github.com/taiyangkaorou-boop/GB_mahjong_server` 进行架构重构与语言重写，采用 **Rust** 实现高并发、低延迟、内存安全的**国标麻将（Chinese Official Mahjong, MCR）**服务端，并接入外部 **C++ 国标麻将规则引擎** 处理合法动作生成、胡牌判定与 81 种番型计分。

### 仓库对照与迁移关系
- **目标仓库（当前工作区）**：`https://github.com/taiyangkaorou-boop/gh_mahjong_server_rust`（Rust 重写后的新服务端实现）。
- **被重构源仓库**：`https://github.com/taiyangkaorou-boop/GB_mahjong_server`（原有协议定义、业务流程、状态机行为与规则对齐参考基线）。

### 核心目标与边界
- **目标**：构建可长期稳定运行的国标麻将游戏后端，支撑房间管理、牌局状态机流转、操作优先级裁决、断线重连、对局回放与持久化存储，并通过自动化单元测试、集成测试、规则对齐与高并发压测保障可靠性。
- **职责划分**：
  - **Rust 侧**：负责网络接入（WebSocket / TCP）、Protobuf 编解码、认证与大厅/匹配、单房间事件循环与状态机、响应优先级（胡 > 碰/杠 > 吃）裁决、超时托管、断线重连恢复、对局日志与数据库持久化、FFI 安全封装。
  - **C++ 规则引擎侧**：负责国标麻将核心牌理与算番逻辑（牌墙/手牌/副露合法性、听牌/胡牌校验、番型组合与番数计算）。避免在 C++ 侧维护跨房间隐式全局状态。
- **重构策略**：以被重构仓库 `https://github.com/taiyangkaorou-boop/GB_mahjong_server` 的协议语义与业务行为为基准对齐，优先保证状态机清晰、模块解耦、FFI 边界安全与可测试性，避免在未验证前盲目引入过度抽象。

---

## 2. 所需技术栈（Tech Stack）

### 语言与运行时
- **Rust**：建议 Edition `2021` 或 `2024`（配合最新稳定版 `rustc` / `cargo`）。
- **异步运行时**：`tokio`（启用 `rt-multi-thread`、`macros`、`net`、`time`、`sync`、`signal` 等按需特性）。
- **C++ 规则引擎互操作**：外部 C++ 规则库，通过 `extern "C"` 暴露稳定 C ABI，结合 `cc`（构建期编译 C++ 源码/静态库）与 `bindgen`（生成原始绑定）或手写安全适配层（推荐将 `unsafe` 隔离在单一 `ffi` 模块内）。

### 网络、协议与序列化
- **传输层**：`tokio-tungstenite`（WebSocket）或 `tokio::net::TcpListener`（自定义帧协议），统一抽象连接会话读写循环。
- **通信协议**：`prost` + `prost-build`（基于 `.proto` 生成消息结构，保持前后端消息字段语义一致）。
- **配置与序列化**：`serde` + `serde_json` + `config` / `toml`（用于服务端配置、压测报告与回放导出）。

### 存储、可观测性与测试
- **数据库**：`sqlx`（异步连接池，搭配 PostgreSQL 存储账号/战绩/对局记录）或 `tokio-postgres`；如需热状态/匹配队列可扩展 `redis`。
- **日志与追踪**：`tracing` + `tracing-subscriber`（结构化日志，按 `room_id` / `match_id` / `user_id` 关联上下文，禁止在高频循环中无节制打印 `trace`/`debug`）。
- **错误处理**：库/领域层使用 `thiserror` 定义强类型错误枚举，应用启动/装配/CLI/测试层使用 `anyhow`。
- **测试与压测**：Rust 原生内置 `#[cfg(test)]` / `#[test]` / `#[tokio::test]` 与 `cargo test`（单元测试、状态机集成测试、FFI 边界测试）、`criterion`（可选，关键路径基准测试），以及高并发模拟客户端压测脚本/工具。

---

## 3. 项目架构与模块说明（Architecture & Modules）

推荐采用 Cargo Workspace 或清晰分层的单仓多模块结构（以单仓多模块为例，便于 Codex 定位文件与增量修改）：

```text
.
├── AGENTS.md
├── Cargo.toml
├── build.rs
├── proto/
│   └── mahjong.proto
├── cpp_engine/                 # 外部 C++ 国标麻将规则引擎（子模块或 vendored 源码）
│   ├── include/
│   └── src/
└── src/
    ├── main.rs                 # 程序入口、配置加载、优雅退出与组件装配
    ├── lib.rs                  # 根模块导出与公共类型重导出
    ├── config.rs               # 环境变量与配置文件解析
    ├── error.rs                # 统一领域错误与 FFI/协议错误映射
    ├── ffi/                    # 唯一允许集中放置 unsafe FFI 封装的边界层
    │   ├── mod.rs
    │   ├── bindings.rs           # C ABI 声明（bindgen 生成或手写对齐）
    │   └── rule_engine.rs        # Safe Rust 包装器（RAII 生命周期、输入校验、结果转换）
    ├── proto/                  # 生成或封装的 Protobuf 消息类型
    │   └── mod.rs
    ├── network/                # 网络接入与连接生命周期管理
    │   ├── mod.rs
    │   ├── server.rs             # 监听、握手、连接接入与背压控制
    │   └── session.rs            # 单客户端连接读写任务、心跳与断线清理
    ├── lobby/                  # 大厅、房间路由与匹配调度
    │   ├── mod.rs
    │   ├── manager.rs            # 房间创建/销毁/索引与消息路由表
    │   └── matcher.rs            # 匹配队列与开局建房触发
    ├── room/                   # 核心对局域：单房间单任务事件循环
    │   ├── mod.rs
    │   ├── actor.rs              # 房间主循环（接收玩家指令/定时器/系统事件）
    │   ├── state_machine.rs      # 牌局阶段流转（等待、发牌、行牌、响应窗口、结算）
    │   ├── priority.rs           # 多家响应冲突裁决（胡 > 碰/杠 > 吃，截胡/顺位）
    │   ├── timer.rs              # 行牌/响应超时托管与倒计时管理
    │   └── snapshot.rs           # 断线重连快照与视角脱敏（隐藏其他玩家暗牌）
    ├── storage/                # 持久化与对局记录
    │   ├── mod.rs
    │   ├── repository.rs         # 数据访问抽象（战绩、结算、对局回放）
    │   └── postgres.rs           # PostgreSQL 具体实现
    └── telemetry/              # 日志初始化与指标统计
        └── mod.rs

```

### 核心运行时数据流（单房间串行模型）

1. **接入层（`network`）**：解码客户端 Protobuf 帧，附带 `session_id` / `user_id` 封装为内部 `InboundEvent`，投递至对应房间的 `mpsc::Sender`。
2. **房间驱动（`room::actor`）**：每个房间独占一个 `tokio::spawn` 任务与 bounded `mpsc` 通道，**串行**处理所有玩家操作、超时事件与房间关闭指令，消除并发修改牌局状态的竞态。
3. **规则计算（`ffi::rule_engine`）**：房间在关键节点（摸牌后出牌/暗杠/自摸校验、他人出牌后吃/碰/明杠/胡校验、流局与最终算番）调用 Safe Rust 规则引擎封装，获取合法动作集合与番型结算结果。
4. **状态广播与落库（`room` / `storage`）**：更新房间状态机，按玩家视角过滤敏感信息后推送状态增量/快照；牌局结束或关键事件异步投递持久化任务，不阻塞房间主循环。

---

## 4. 编码规范（Coding Conventions）

### 4.1 文件与目录命名规范

* **统一使用 `snake_case`（小写字母 + 下划线）**，禁止使用 `camelCase` 或空格/连字符（Cargo 依赖包名除外）。
* **模块文件**：
* 优先使用 `foo.rs` + `foo/` 子模块目录（Rust 2018+ 推荐风格），避免过度依赖 `mod.rs`，除非目录聚合导出语义明确。
* 文件名应表达**职责或领域概念**，如 `state_machine.rs`、`priority.rs`、`rule_engine.rs`，避免 `utils.rs`、`common.rs`、`misc.rs`、`helper2.rs` 这类泛化文件。


* **测试文件**：
* 单元测试放在对应源码文件的 `#[cfg(test)] mod tests { ... }` 中。
* 集成测试放在 `tests/` 目录下，按测试主题命名，如 `tests/room_state_machine.rs`、`tests/ffi_rule_engine.rs`。



### 4.2 类型、函数、变量与常量命名规范

* **类型、结构体、枚举、Trait**：使用 **`UpperCamelCase`（PascalCase）**，采用名词或名词短语，如 `RoomActor`、`ActionPriority`、`RuleEngineClient`。
* 枚举变体同样使用 `UpperCamelCase`，如 `GamePhase::WaitingResponse`、`PlayerAction::Kong`。


* **函数与方法**：使用 **`snake_case`**，采用**动词或动词短语**明确表达动作或查询意图：
* 普通操作/命令：`handle_player_action`、`resolve_claim_priority`、`build_reconnect_snapshot`。
* 获取/转换/校验：`get_legal_actions`、`into_proto_msg`、`validate_tile_count`（返回 `Result` 或 `bool` 时语义需清晰）。
* 避免含糊命名如 `do_work`、`process_data`、`run_logic`。


* **局部变量、字段与模块名**：使用 **`snake_case`**。布尔字段或谓词函数建议使用 `is_`、`has_`、`can_` 前缀，如 `is_connected`、`can_hu`。
* **常量与 `static**`：使用 **`SCREAMING_SNAKE_CASE`**，如 `DEFAULT_TURN_TIMEOUT_SECS`、`MAX_PLAYERS_PER_ROOM`。

### 4.3 `unsafe`、FFI 与内存安全规范

* **集中隔离**：所有 `unsafe` 代码必须集中在 `src/ffi/` 下，业务模块（`room/`、`lobby/`、`network/`）禁止直接编写 `unsafe` 块。
* **强制 `// SAFETY:` 注释**：每一处 `unsafe` 块或 `unsafe fn` 都必须紧跟 `// SAFETY:` 注释，明确说明指针有效性、生命周期、对齐要求、线程安全或别名不变量。
* **所有权与生命周期显式化**：C++ 分配的内存必须由对应的 C++ 释放函数回收（建议在 `Drop` 中安全释放）；跨 FFI 传递的切片/缓冲区长度必须显式校验，防止越界读写或空指针解引用。

### 4.4 错误处理、并发与日志规范

* **禁止生产代码随意 `unwrap()` / `expect()**`：除明确不可能失败的静态常量初始化或单元测试外，业务逻辑必须显式处理 `Result` / `Option`，向上传播上下文错误。
* **有界 Channel 与背压**：房间收件箱与跨任务队列优先使用 `tokio::sync::mpsc::channel`（有界队列），防止慢消费或突发流量导致内存无限增长；房间状态更新时注意避免在持有锁或跨越 `.await` 时传递非 `Send` 的 C++ 原始资源。
* **时间与随机数抽象**：涉及超时、倒计时、洗牌与随机策略时，尽量通过可注入参数或清晰封装的时间/随机源实现，便于确定性单元测试与回放复现。
* **注释与文档**：公开模块、结构体、枚举、Trait 和关键函数使用 `///` 编写简洁文档注释；复杂业务规则（如多胡截胡、抢杠胡、流局判定、番型互斥/计分规则）用行内注释说明“为什么”，不写复述代码字面的废话。

### 4.5 测试规范：单元测试、文档测试与集成测试（Testing Conventions）

本项目遵循 Rust 官方三层测试体系（参考《通过例子学 Rust》第 21 章），作为良好软件工程的基础保障：

* **1. 单元测试（Unit Testing）**：
  * 放在对应源码文件的 `#[cfg(test)] mod tests { ... }` 中，直接测试模块内公开及私有逻辑，覆盖正常路径、边界条件与异常/非法输入。
  * 每新增或实质修改一个功能模块后，必须补充单元测试并优先聚焦运行（例如 `cargo test --lib <module_path>`）。
* **2. 文档测试（Doc Testing）**：
  * 在对外公开模块、结构体、枚举与方法（`pub` API）的 `///` 文档注释中提供可编译、可执行的 Rust 示例代码块，确保文档与真实接口行为保持同步。
  * 使用 `cargo test --doc` 执行文档测试，并配合 `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` 确保文档与链接零告警。
* **3. 集成测试（Integration Testing）**：
  * 放在根目录 `tests/` 目录下（如 `tests/room_settings.rs`、`tests/server_end_to_end.rs`），作为外部调用方仅通过 crate 公开 API 或完整端到端接口验证模块协作与业务闭环。
  * 多个集成测试复用的公共辅助函数放在 `tests/common/mod.rs` 中（避免被 Cargo 当作独立测试目标编译），使用 `cargo test --test <name>` 或 `cargo test` 运行。
* **关键模块测试重点**：
  * **FFI / 规则引擎封装（`ffi/`）**：测试空指针/越界/非法牌型输入保护、起和番门槛判断、正常算番与合法动作返回映射，以及生命周期释放无泄漏。
  * **房间状态机与裁决（`room/`）**：测试阶段跃迁、多玩家响应优先级（胡 > 碰/杠 > 吃）、局内设置组合、超时托管触发与重连快照脱敏。
  * **网络/协议/持久化（`network/`、`proto/`、`storage/`）**：测试消息编解码往返一致性、异常帧处理与核心数据映射逻辑。
* **测试不通过不得视为完成**：若任一层测试失败，必须修复后再汇报；汇报时需分别列出单元测试、文档测试与集成测试的结果。

### 4.6 Codex 协作与修改约束

* **最小化与聚焦变更**：每次任务仅修改与当前目标直接相关的文件，不顺手大范围重命名或重写无关模块。
* **先读后改**：修改现有文件或接入 C++ 接口前，先参考 `https://github.com/taiyangkaorou-boop/GB_mahjong_server` 的既有协议/业务约定与当前仓库 `.proto` 定义、C++ 头文件及现有测试。
* **自检闭环**：完成代码修改后，运行 `cargo check`、`cargo clippy`、`cargo test`（涵盖单元测试、文档测试 `cargo test --doc` 与集成测试）以及 `cargo doc --no-deps`（如环境具备），并明确汇报变更文件、测试结果与遗留风险。

### 4.7 Git 分支管理规范

* **禁止在 `main` 分支直接开发**：`main` 分支仅用于跟踪最新发布的 `tag`，不得用于日常开发提交。
* **统一在 `dev` 下开发**：所有日常开发、重构与修复均在 `dev` 分支（或基于 `dev` 切出的分支）上进行；开始修改代码前须先确认当前不在 `main` 分支。
* **发版跟踪 `tag`**：仅在发布新版本 `tag` 时将 `main` 更新到最新 `tag` 对应的提交。

