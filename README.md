# 国标麻将 Rust 服务端

当前版本为 v0.3.0，在 v0.2.0 基础上向后兼容单局、16 盘好友赛、16 盘计分赛和三档人机练习。新客户端可使用协商解散、个人战绩统计、排位积分和公开观战，也可按积分匹配 4、8 或 16 盘比赛。单进程 Tokio 服务通过 HTTP 和 WebSocket 接入，每个房间独占一个有界收件箱。PostgreSQL 保存账号、好友、行牌恢复日志、结算待办、战绩、牌谱、段位和 GM 复核记录。

升级和新接口请先阅读 [v0.3.0 接入与运维](docs/operations_v0_3_0.md)。[复查报告](docs/review_v0_3_0.md)记录了分支、兼容性、故障复现及验收范围。

参阅 [v0.2.0 玩法、接口与升级说明](docs/release_v0_2_0.md) 和 [配套客户端](https://github.com/taiyangkaorou-boop/gh_mahjong_client/tree/v0.2.0)。

## 本地运行

准备 Rust 稳定版、支持 C++14 的本机编译器，以及已创建的 PostgreSQL 数据库。数据库用户需要在该库创建表和索引的权限。构建时由 Cargo 编译内置规则库和 Protobuf 定义。

```powershell
$env:DATABASE_URL = "postgres://mahjong:YOUR_PASSWORD@127.0.0.1:5432/mahjong"
$env:GBMJ_LISTEN = "127.0.0.1:8080"
$env:GBMJ_GM_TOKEN = "YOUR_ADMIN_TOKEN"
cargo run --locked --release
```

`GET /healthz` 返回 `ok`。设置非空管理令牌后，访问 `/gm` 可查看在线人数、队列、房间和归档异常，给单局房间添加指定难度的电脑，复核举报和告警，封禁或解封账号。房主入座、所有座位准备后由房主开局。

也可以把配置文件路径作为第一个参数传给程序，例如 `cargo run --release -- server.toml`。TOML 支持 `listen`、`database_url`、`gm_token`、`max_rooms`、`max_connections`、`auto_pass_ms`（默认 `250`，`0` 关闭）、`db_max_connections`（默认 `32`，范围 `4..=512`）、`db_synchronous_commit`（默认 `true`）和 [policy 段位与告警策略](docs/release_v0_2_0.md)。上述三个环境变量分别覆盖文件里的相应设置。默认监听 `0.0.0.0:8080`，房间上限 2000，连接上限 10000。

## 日志与故障定位

服务器同时写控制台标准错误和工作目录下的 `logs/gbmj.YYYY-MM-DD.log`，默认最低级别为 `INFO`。文件按 UTC 自然日轮转，保留当天和前六天，同日重启会追加。启动和运行期间只清理本服务命名的过期日志。

| 级别 | 适合定位的问题 |
| --- | --- |
| TRACE | 用户会话的鉴权成功、连接和断开 |
| INFO | 服务开始监听或正常停止、对局开始或结算 |
| WARNING | 收到错误格式的协议帧、客户端消费过慢导致发送队列满 |
| ERROR | 规则引擎失败、房间计时器失败、数据库故障和结算写入重试 |
| FATAL | 整个服务无法运行，例如启动配置无效、数据库初始化失败、端口绑定失败 |

用 `GBMJ_LOG_LEVEL` 指定最低等级，可选 `trace`、`info`、`warning`、`error`、`fatal`。例如 `warning` 会输出 WARNING、ERROR 和 FATAL。`trace` 开启本服的详细日志，第三方库保留警告和错误。用 `GBMJ_LOG_DIR` 改目录。未设置 `GBMJ_LOG_LEVEL` 时沿用 `RUST_LOG` 的模块过滤。日志初始化失败会在标准错误输出 FATAL 并以非零状态退出。

例如用 `rg -F 'match_id=对局编号' logs` 串起一局的开局、结算及写入重试。根据故障类型还可检索 `room_id`、`user_id` 或 `turn_id`。对局逐步回看使用玩家的牌谱接口。

## 客户端接口

- `POST /v1/register` 和 `POST /v1/login` 接收含 `user`、`pass` 的 JSON。登录返回 `uid`、`token`。客户端连接 `/ws` 后在 8 秒内发送 `C2S_AUTH`。一个 WebSocket 二进制消息承载一个 `Envelope`。
- 手动建房、入座、准备、动作和结算沿用旧协议。弃牌或加杠后默认 `auto_pass_ms`（250 ms）自动为仅能选“过”的未响应座位过牌；旧客户端补发同回合一次“过”会被静默接受。匹配客户端可发送空消息 `C2S_MATCH_JOIN`（50）或 `C2S_MATCH_CANCEL`（51）。服务端用 `S2C_MATCH_STATE`（52）告知排队状态，凑齐四人后按排队顺序落座并直接发牌。
- 新客户端重连认证后发送 `C2S_GAME_SYNC`（84）。回复 `S2C_GAME_SNAPSHOT`（85）包含自己的手牌、公开牌面、阶段、回合号、计时和本人合法动作。对手暗杠只显示类型。旧客户端继续接收原房间状态和对局事件。
- `GET /v1/matches` 返回本人最近 100 盘战绩。`GET /v1/replays/{match_id}` 默认返回本人视角，加 `?seat=0` 至 `?seat=3` 可分别读取东、南、西、北家的视角。请求使用 `Authorization: Bearer <token>`。结算归档后仅参赛者可读，另可在整场结束后由参赛者主动分享给持码的登录用户。未登录返回 401，非法座位返回 400，未获授权或没有记录返回 404。
- 四个视角逐帧对齐，切换时保留数组下标，同一毫秒可能有多帧。`at_ms` 是距开局的毫秒数，`envelope` 是与实时消息相同的 Protobuf 字节数组。新牌谱的可选 JSON 字段 `private_tile` 使用协议牌值，仅出现在庄家视角的发牌帧（补花后的开局进张）和暗杠者视角的暗杠帧（实际杠牌）。其他玩家的摸牌在该视角中仍然盖住。旧牌谱也可切换座位，遇到缺少牌值的暗杠应保留未知状态。

完整字段见 [Protobuf 定义](proto/gbmj.proto)。旧接口语义参照 [Go 服务 v0.0.2 客户端文档](https://github.com/taiyangkaorou-boop/GB_mahjong_server/blob/v0.0.2/docs/frontend-api.md)。

## 规则与实现

规则引擎固定在 Go 服务 v0.0.2 使用的提交，保留番型 1 至 81 以及编号 82 的明暗杠（5 番）。花牌计入支付总番，起和须满 8 个非花番。点炮时保留和牌者原有立牌，外加弃牌判和。相同优先级的多家报和按距出牌者的顺位截胡。[引擎源码版本](https://github.com/zheng-fan/GB-Mahjong/tree/ace2c52f13e1ae4473fc267d8a86504167708334)

| 代码位置 | 职责 |
| --- | --- |
| [network](src/network) 与 [lobby](src/lobby.rs) | 连接替换、鉴权、匹配、房间索引与 GM 接口 |
| [room](src/room) | 房间任务、时钟、状态机、响应优先级、快照和 AI 决策 |
| [ffi](src/ffi) 与 [C ABI](cpp_engine/include/rule_engine.h) | 校验牌号、张数和副露，把规则库的算番、听口和动作集合转换为 Rust 类型 |
| [storage](src/storage.rs) 与 [数据库表](src/storage/schema.sql) | 账号、好友、会话、恢复日志、结算、排行榜、牌谱授权和管理记录 |

绝张按该次弃牌之前已经亮出的同种牌数判定。庄家的最后进张单独记录，开局其他座位补花时保留这一张；庄家第十四张本身为花牌时追踪其补牌。

规则库位于 `cpp_engine/vendor`，保留上游 MIT 许可证。移植处将 GNU 范围 case 展开为标准 C++ 常量，显式声明默认复制构造并消除编译警告。

## 验证

[历史容量测试](docs/capacity_v0_1_0.md) 记录旧版本在 1 核、1 GB 和 1 Mbps 预算下的表现。v0.2.0 与 v0.3.0 新增逐步持久化、可选听牌计算、公开观战与异步结算归档，正式部署前应按实际磁盘、数据库与网络条件重新压测。

```powershell
cargo check --locked --all-targets
cargo test --locked
cargo test --locked --example load_test
cargo clippy --locked --all-targets -- -D warnings
```

使用独立、空闲的测试库运行数据库和真实网络集成测试。测试会创建随机命名的账号、对局和回放记录，启动并结束本地测试进程，等待真实的 10 秒局间倒计时和 60 秒重连窗口。请勿使用生产库。

```powershell
$env:GBMJ_TEST_DATABASE_URL = "postgres://mahjong:YOUR_PASSWORD@127.0.0.1:5432/mahjong_test"
cargo test --locked --all-targets -- --include-ignored
```

对已经启动的测试服务运行多房间压测。以下命令创建 256 个测试账号并登录，随后同时匹配并打完 64 局。输出统计从开始匹配到收到结算的耗时，账号准备阶段单独执行。

```powershell
cargo run --locked --release --example load_test -- 127.0.0.1:8080 64
```

最后可加 `--sync` 或 `--waits`，在每次弃牌或过牌前请求基础快照或附听口的快照。两种模式都验证座位、回合、合法动作，并输出快照往返时间的 P50、P95、P99 和最大值，单位为微秒。参阅 [v0.2.0 发布前验证](docs/release_v0_2_0.md#发布前验证)。
