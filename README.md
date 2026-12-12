# Adaptive Alpha 参考选手

Adaptive 是供选手开发和对战的参考实现。它沿用 r2.6 的启发式策略，从开局就同时考虑建设、反攻与按需防守，并支持组合动作和低库存补采。

## 构建与运行

需要 Linux 和 Rust 1.98.0。将官方 `server` 和本仓 `adaptive_bot` 放在同一目录下。本仓通过相对路径依赖官方 SDK 与游戏类型，可以独立构建和测试。

从本仓运行两场自对战，第二场交换阵营。

```sh
cargo build --release --locked
cargo test --release --locked
cargo build --release --locked --manifest-path ../server/Cargo.toml
../server/target/release/arena-runner tournament --out runs/adaptive-demo \
  --client "$PWD/target/release/adaptive-bot" --client "$PWD/target/release/adaptive-bot" \
  --matches 2 --maps 1 --seed 12648430
```

每次运行需指定新的输出目录。用 [Tactical Replay](../server/viewer/app/README.md) 打开其中的 `.iarp` 回放。赛后可生成计时报告。

```sh
../server/target/release/arena-runner timing-report --out runs/adaptive-demo > /dev/null
```

查看 `runs/adaptive-demo/timing.json` 中的 `server_receipts`。按场次、阵营和轮次分组，取组内最大的 `received_at_ms`，即可比较每轮最后一条动作流的到达时间。这个值包含进程调度和通信开销。没有提交记录的轮次应单独统计。

当前[默认配置](../server/docs/spec/rules/06-configuration.md)为 800 轮、120 个 Portal、8000 m 最大链距。策略读取服务端下发的 `GameConfig`。开发时可用 `--rounds 50` 缩短比赛。`--fast` 将决策窗口压到 40 ms，仅用于协议冒烟。

客户端启动接口是两个位置参数：

```sh
target/release/adaptive-bot <server-socket> <十进制无符号种子>
```

阵营由服务器分配。两方必须在握手窗口内连接，日常使用调度器统一启动。程序正常结束时输出双方得分；启动／SDK 错误退出码为 2，比赛中止为 3。

## 与另一个选手对战

在 server 目录执行，两个 `--client` 分别指向独立构建的二进制；同一路径也可以登记两次做自对战：

```sh
target/release/arena-runner tournament --out runs/alpha-duel \
  --client ../adaptive_bot/target/release/adaptive-bot --client /absolute/path/to/your-bot \
  --matches 2 --maps 1 --rounds 800 --seed 12648430 \
  --sandbox target/release/sandbox-runner
```

调度器按赛程分配阵营并记录二进制哈希、地图、种子、比赛记录和排名。它要求新的输出目录。开发时可以省略 `--sandbox`；并发数通过 `--workers` 设置，过多并发会争用每轮决策时间。

审核本仓：

```sh
../server/target/release/audit --root ../server --participant .
```

审核涵盖本仓源码、依赖声明和本仓 Cargo.lock。选手不得通过复制系统接口绕过 SDK；完整准入要求见 [官方规则](../server/docs/spec/rules/README.md)。

## 从哪里开始读

| 文件 | 职责 |
|---|---|
| [src/main.rs](src/main.rs) | 读取启动参数，连接服务器，输出结果 |
| [src/client.rs](src/client.rs) | 实现 SDK 的 `ClientBot`：选择出生、读取观察、提交动作与结束本轮 |
| [src/adaptive.rs](src/adaptive.rs) | 策略入口：汇总建设、攻击、防守候选并统一分配 |
| [src/build.rs](src/build.rs) | 建场计划、替代任务、分配复核和动作生成；`CoreParams` 集中放置启发式参数 |
| [src/tasks.rs](src/tasks.rs) | 任务优先级、人员容量与共享预约 |
| [src/attack.rs](src/attack.rs)、[src/defense.rs](src/defense.rs) | 生成攻击／防守候选，共用建设分配器 |
| [src/value.rs](src/value.rs) | 按到达时间、场收入、威胁和资源估计任务价值 |
| [src/compound.rs](src/compound.rs) | 在合法顺序和预算内组合 Recharge／Attack 与 Move／Link／Hack，安排低库存补采 |
| [src/geometry.rs](src/geometry.rs) | 维护连线可行性，筛选建场候选，估算夺点后可建的最大场 |
| [src/sample.rs](src/sample.rs)、[src/common.rs](src/common.rs) | 相近分值抽样、冷却记忆、合法动作辅助 |
| [src/opponent.rs](src/opponent.rs)、[src/rng.rs](src/rng.rs) | 公开事件推断与可复现随机流 |

```plantuml
@startuml
start
:SDK 提供本阵营 Observation;
:更新连线状态与近期威胁;
:复核主副建场计划，按需重新搜索;
:生成建设、进攻、按需防守候选;
:共享预约板分配人员并复核协作队伍;
:合并兼容辅助动作与补采;
:按顺序提交每个 Agent 的动作流;
:Commit 结束本轮;
stop
@enduml
```

编写自己的策略时，可保留 `main.rs` 的连接方式及 `client.rs` 的 SDK 调用，只替换策略决策部分。最小的策略接口只有初始化、选择出生点、根据 `Observation` 返回有序动作流；其余模块是 Adaptive 的具体实现，不是 SDK 的接入要求。

每场必须创建新的策略实例，让同一个实例从出生选择持续运行到终局。只读取己方合法观察；不要用完整回放或敌方私有状态参与决策。一个 Agent 的主动作每轮只有一个，辅助动作仍受移动、命令条数、冷却、资源和结算顺序限制。SDK 提交按实际到达时间分桶，离线测试中设置的虚拟 bucket 不会随客户端提交发送。

## 如何控制搜索开销

- 出生时用地图和配置筛掉超距或穿过第三个 Portal 的连线。场上 Link 变化时重新检查交叉和占用。每次选择顶点时读取最新归属，避免把易主的 Portal 当成己方据点。
- 主副计划需要同时更新时只搜索一次。枚举三角形时优先复用己方已有边，其次比较面积，最后按顶点编号打破平局。只保留前 `ValueParams::max_field_candidates` 个候选（默认 24 个）做详细估值。
- 攻击估值复用同一张连线表。建设和防守共用本轮的威胁统计，仅读取最近窗口内的公开事件。

连线表的空间开销随 Portal 数量平方增长。候选上限限制了内存和详细估值次数，密集地图仍可能需要枚举全部三角形。

## 能力边界与来源

- 保留按需最多两人防守、从开局竞争的反攻、组合建设动作、低库存顺路／当轮可达补采。
- 尚未实现多轮后勤接力、全局最优任务分配或 Transfer 规划。Transfer 价值继续留待更成熟策略评估。
- 没有其它策略、策略注册表、消融开关入口或历史批量实验驱动。历史数据留在 server 的 [balance 文档](../server/docs/balance/README.md) 中。
- 原实现位于 server 提交 `65a5855a27b5da037bf1705ee43f0810113926c9` 的 `crates/arena-bots/src/r2/`；迁移保留 r2.6 默认决策，移除无关策略和研究记录接口。规则调整与仓库职责见 [Alpha 迁移记录](../server/docs/design/alpha-reference.md)。
