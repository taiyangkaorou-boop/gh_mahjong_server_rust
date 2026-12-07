# 国标麻将 Rust 服务端

单进程 Tokio 服务提供 HTTP 注册和登录、WebSocket 对局、好友和聊天、四人匹配、断线重连、GM 后台与电脑玩家。每个房间各有一个有界收件箱。PostgreSQL 保存账号、好友、战绩和已结算对局的回放。进行中的房间保存在内存中。

## 本地运行

准备 Rust 稳定版、支持 C++14 的本机编译器，以及已创建的 PostgreSQL 数据库。数据库用户需要在该库创建表和索引的权限。构建时由 Cargo 编译内置规则库和 Protobuf 定义。

```powershell
$env:DATABASE_URL = "postgres://mahjong:YOUR_PASSWORD@127.0.0.1:5432/mahjong"
$env:GBMJ_LISTEN = "127.0.0.1:8080"
$env:GBMJ_GM_TOKEN = "YOUR_ADMIN_TOKEN"
cargo run --locked --release
```

`GET /healthz` 返回 `ok`。访问 `/gm` 可查看房间、为指定房间的空座位加入已准备的电脑玩家。GM 路由随非空管理令牌启用。房主入座、所有座位准备后仍由房主开局。

也可以把配置文件路径作为第一个参数传给程序，例如 `cargo run --release -- server.toml`。TOML 支持 `listen`、`database_url`、`gm_token`、`max_rooms` 和 `max_connections`。上述三个环境变量分别覆盖文件里的相应设置。默认监听 `0.0.0.0:8080`，房间上限 2000，连接上限 10000。

## 客户端接口

- `POST /v1/register` 和 `POST /v1/login` 接收含 `user`、`pass` 的 JSON。登录返回 `uid`、`token`。客户端连接 `/ws` 后在 8 秒内发送 `C2S_AUTH`。一个 WebSocket 二进制消息承载一个 `Envelope`。
- 手动建房、入座、准备、动作和结算沿用旧协议。匹配客户端可发送空消息 `C2S_MATCH_JOIN`（50）或 `C2S_MATCH_CANCEL`（51）。服务端用 `S2C_MATCH_STATE`（52）告知排队状态，凑齐四人后按排队顺序落座并直接发牌。
- 新客户端重连认证后发送 `C2S_GAME_SYNC`（84）。回复 `S2C_GAME_SNAPSHOT`（85）包含自己的手牌、公开牌面、阶段、回合号、计时和本人合法动作。对手暗杠只显示类型。旧客户端继续接收原房间状态和对局事件。
- `GET /v1/matches` 返回本人最近 100 局的战绩。`GET /v1/replays/{match_id}` 返回本人视角的回放帧。这两个接口使用登录令牌作为 `Authorization: Bearer <token>`。回放按数组顺序播放，`at_ms` 是距开局的毫秒数，`envelope` 是可直接解码的 Protobuf 字节数组。结算消息的新增字段 `match_id` 关联战绩与回放。后台在一个事务中写入一局的四家记录。

完整字段见 [Protobuf 定义](proto/gbmj.proto)。旧接口语义参照 [Go 服务 v0.0.2 客户端文档](https://github.com/taiyangkaorou-boop/GB_mahjong_server/blob/v0.0.2/docs/frontend-api.md)。

## 规则与实现

规则引擎固定在 Go 服务 v0.0.2 使用的提交，保留番型 1 至 81 以及编号 82 的明暗杠（5 番）。花牌计入支付总番，起和须满 8 个非花番。点炮时保留和牌者原有立牌，外加弃牌判和。相同优先级的多家报和按距出牌者的顺位截胡。[引擎源码版本](https://github.com/zheng-fan/GB-Mahjong/tree/ace2c52f13e1ae4473fc267d8a86504167708334)

| 代码位置 | 职责 |
| --- | --- |
| [network](src/network) 与 [lobby](src/lobby.rs) | 连接替换、鉴权、匹配、房间索引与 GM 接口 |
| [room](src/room) | 房间任务、时钟、状态机、响应优先级、快照和 AI 决策 |
| [ffi](src/ffi) 与 [C ABI](cpp_engine/include/rule_engine.h) | 校验牌号、张数和副露，把规则库的算番、听口和动作集合转换为 Rust 类型 |
| [storage](src/storage.rs) 与 [数据库表](src/storage/schema.sql) | 账号、好友、会话与异步结算落库 |

绝张按该次弃牌之前已经亮出的同种牌数判定。庄家的最后进张单独记录，开局其他座位补花时保留这一张；庄家第十四张本身为花牌时追踪其补牌。

规则库位于 `cpp_engine/vendor`，保留上游 MIT 许可证。移植处将 GNU 范围 case 展开为标准 C++ 常量，显式声明默认复制构造并消除编译警告。

## 验证

```powershell
cargo check --locked --all-targets
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

使用专用测试库运行数据库和真实网络集成测试。这些测试会创建随机命名的账号、对局和回放记录。

```powershell
$env:GBMJ_TEST_DATABASE_URL = "postgres://mahjong:YOUR_PASSWORD@127.0.0.1:5432/mahjong_test"
cargo test --locked -- --include-ignored
```

对已经启动的测试服务运行多房间压测。以下命令创建 256 个测试账号并登录，随后同时匹配并打完 64 局。输出统计从开始匹配到收到结算的耗时，账号准备阶段单独执行。

```powershell
cargo run --locked --release --example load_test -- 127.0.0.1:8080 64
```
