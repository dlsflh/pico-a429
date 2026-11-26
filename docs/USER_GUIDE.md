# Pico-429 软件使用与通信协议手册

本手册涵盖基于 **Raspberry Pi Pico 2 (RP2350)** 的固件编译与烧录、纯 Rust 上位机 `pico429` 命令参考、TOML 配置文件规范、MCP 智能体服务集成以及 16 字节二进制 USB CDC 协议规范。

---

## 一、 固件编译与烧录

### 1. 推荐方式：`cargo xtask` 工作流

工作空间内置纯 `std` 零外部依赖的 `xtask`，所有编译指令前会自动执行 `cargo-machete` 检查未使用依赖（建议先安装：`cargo install cargo-machete --locked`；若发现冗余可加 `--fix-deps` 或运行 `cargo xtask deps fix` 自动移除）。

`xtask` 按构建类型自动匹配调试开关：
* **`dev` 构建默认启用 `--features debug-rtt`**：开启 `defmt` + `defmt-rtt` + `panic-probe`，配合 SWD 探针实时输出 RTT 日志与 panic 定位（`debug = "line-tables-only"` 加速链接，需要完整局部变量调试可加 `--full-dwarf`）。
* **`release` 构建默认无调试（`no-debug`）**：剥离 RTT 控制块、阻塞式日志写入与 `panic-probe`（发生 panic 时关中断并执行 `wfi()` 停机保现场），适合脱机与量产运行。

两端均可通过 `--debug-rtt` / `--no-debug` 显式覆盖：

```bash
# 1. 有调试模式 (SWD + RTT)：编译 dev+debug-rtt 并通过 probe-rs 烧录挂载实时日志
cargo xtask fw debug
cargo xtask fw debug --probe <SPEC>     # 多探针时指定探针（或设置环境变量 PROBE_RS_PROBE）
cargo xtask fw debug --release          # 在 release 优化下联调 RTT 时序

# 2. 无调试模式 (量产烧录)：编译 release 净版 -> 软件触发 bootsel -> picotool 烧录并自动重启
cargo xtask fw flash
cargo xtask fw flash --swd              # 改用 SWD 探针烧录（不挂载 RTT）
cargo xtask fw build --release --uf2    # 仅生成 pico429.uf2

# 3. 宿主机与全流程验证
cargo xtask host build --no-mcp         # 纯串口 CLI 快速构建（跳过 MCP 依赖，冷编译大幅提速）
cargo xtask host test                   # 运行 arinc429-core 与 pico429 全量测试
cargo xtask host install                # 安装完整版 pico429（含 MCP）至 ~/.cargo/bin
cargo xtask ci                          # 依赖检查 + 测试 + 固件双模式编译验证
```

### 2. 手动编译与烧录（不依赖 `xtask`）

```bash
# 编译 Release 无调试固件（如需 RTT 调试请追加 --features debug-rtt）
cargo build --package pico-429-firmware --target thumbv8m.main-none-eabihf --release

# 转为 UF2（picotool 需用 -t elf 显式指定输入格式）
picotool uf2 convert target/thumbv8m.main-none-eabihf/release/pico-429-firmware -t elf pico429.uf2
```

进入烧录模式并写入：
1. 若设备已运行本固件，可执行 `pico429 bootsel` 软件重启进 BOOTSEL；或按住板载 **BOOTSEL** 按钮重新插拔 USB；
2. 执行 `picotool load -t elf target/thumbv8m.main-none-eabihf/release/pico-429-firmware -x` 直接写入并重启（或将 `pico429.uf2` 拖入挂载盘符）。

---

## 二、 纯 Rust 上位机与 CLI 参考 (`crates/pico429`)

### 1. 安装与运行

```bash
# 推荐：安装为全局命令（默认包含 MCP 服务；纯命令行可追加 --no-default-features）
cargo install --path crates/pico429

# 或直接通过 cargo 运行
cargo run --release --package pico429 -- status
```

> 全局参数：`--port <PORT>`（`-p`）可显式指定串口（如 `COM3`、`/dev/ttyACM0`）；省略时自动探测 Raspberry Pi Pico CDC 端口。

### 2. 核心子命令速查

```bash
# 1. 状态查询与模式控制
pico429 status
pico429 config mode run                 # 切换至 Operational（激活物理总线）
pico429 config mode config              # 切换至 Config（总线高阻静默）

# 2. 单通道配置与硬件 Label 过滤
pico429 config channel 0 --dir tx --speed high
pico429 config channel 1 --dir rx --speed low --run   # 配置后自动切入 Operational 模式
pico429 config channel 2 --disable                    # 停用指定通道

pico429 config filter 1 --allow 310                   # CH1 白名单放行八进制 Label 310
pico429 config filter 1 --block 377                   # CH1 黑名单屏蔽 Label 377
pico429 config filter 1 --clear                       # 清除 CH1 过滤规则（恢复全放行）

# 3. 片上 4 槽位 Flash Profile 管理 (槽位 0..3)
pico429 config profile apply profiles/loopback_ch0_ch1.toml --slot 0
pico429 config profile list                           # 列出 4 个槽位状态、Boot 标记、CRC16 与名称
pico429 config profile save 0 --name "Bench_A"        # 保存当前运行时通道与过滤配置到槽位 0
pico429 config profile load 0                         # 从槽位 0 加载并进入 Operational 模式
pico429 config profile boot 0                         # 设槽位 0 为上电自启动配置
pico429 config profile clear-boot                     # 清除开机自启动（上电保持 Config 静默基态）
pico429 config profile clear 0                        # 擦除指定槽位

# 4. 单字发送、高吞吐流式发送与监听
pico429 send --channel 0 --label 310 --data 0x1234 --sdi 1 --ssm 3 --parity odd
pico429 stream --channel 0 -n 10000 --speed high --data 0xE048D013
pico429 listen --channel 1 -n 100 --timeout 10        # 省略 --channel 则同时监听全 12 通道

# 5. 硬件环回闭环自检 (BIT)
# count <= 8 时验证 8 组基准航电向量；count > 8 时额外追加 count 帧全速流式闭环校验
pico429 bit --tx 0 --rx 1 --speed high --count 1000

# 6. 软件切入 USB BOOTSEL 烧录模式
pico429 bootsel
```

---

## 三、 原生 MCP 智能体服务 (`mcp` feature)

`pico429` 默认开启 `mcp` 特性，内置 stdio 传输的 MCP 服务器，供 AI 编程助手在独立会话中直接连接并操纵硬件。

> 注意：MCP 服务启动后会独占打开设备 USB CDC 串口，因此不能与手动 `pico429` 串口命令同时运行；但可以与 SWD（`probe-rs` RTT）调试并行。MCP 完全不依赖固件开启 `debug-rtt`，可直接在无调试 Release 固件上稳定运行。

### 1. 启动与客户端配置

```bash
pico429 mcp serve
```

在 Claude Desktop、Cursor 或 Antigravity 的 `mcpServers` 中添加：

```json
{
  "mcpServers": {
    "pico429": {
      "command": "pico429",
      "args": ["mcp", "serve"]
    }
  }
}
```

### 2. MCP 工具清单（10 项原子工具）

1. `pico429_get_status`：查询固件连通性、运行模式及 12 通道配置与收帧/溢出/奇偶错误统计。
2. `pico429_set_operating_mode`：在 `config`（静默）与 `operational`（运行）模式间切换。
3. `pico429_configure_channels`：批量配置指定通道方向、速率及可选运行模式。
4. `pico429_send_word`：编码并发送单帧 ARINC 429 航电字（Label/Data/SDI/SSM/Parity）。
5. `pico429_stream_send`：按信用流控持续注入字流；超出超时时间自动转后台任务继续执行。
6. `pico429_stream_status`：查询后台流式发送任务的当前状态与已发字数。
7. `pico429_abort_stream`：中止通道发流任务并向固件下发 `ABORT_TX` 排空队列与硬件 FIFO。
8. `pico429_fetch_telemetry`：从上位机 32,768 深度环形缓冲区分页读取最近接收帧（支持 Label 过滤）。
9. `pico429_get_latest_labels`：从当前值表（CVT）$O(1)$ 无锁读取指定通道各 Label 最新值。
10. `pico429_run_bit`：自动配置 TX/RX 环回并运行闭环发收校验，返回准确度与吞吐统计。

---

## 四、 12 通道 TOML 配置文件规范

上位机使用声明式 TOML 配置 12 通道，过滤策略（`filter_mode`）与 Label 集合（`labels`）严格分离：

```toml
[profile]
name = "Avionics_Flight_Bench"
version = "1.0"
boot_slot = 0          # 可选：apply 时同时持久化到指定 Flash 槽位 (0..3)

[global]
mode = "BIN"

[channel.0]
direction = "TX"
speed = "high"

[channel.1]
direction = "RX"
speed = "high"
filter_mode = "whitelist"
labels = ["310", "203", "001"]

[channel.2]
direction = "RX"
speed = "low"
filter_mode = "blacklist"
labels = ["377"]

[channel.3]
direction = "RX"
speed = "high"
filter_mode = "none"
labels = []

[channel.4]
direction = "DISABLED"
```

* `direction`：`"TX"`、`"RX"`、`"DISABLED"`（未列出的通道默认为 `"DISABLED"`）。
* `speed`：`"high"`（100 kbps）、`"low"`（12.5 kbps）。
* `filter_mode`：`"none"`（全放行，默认）、`"whitelist"`（白名单）、`"blacklist"`（黑名单）。
* `labels`：八进制 Label 字符串数组（`000` ~ `377`，允许带 `"0o"` 前缀）。

---

## 五、 固件状态机与安全联锁

```text
       上电复位 (Reset)
             │
      ┌──────┴─────────────────────────┐
      │ 无自启动 Profile                │ Flash 存在有效 boot_slot
      ▼                                ▼
┌───────────────────────────┐    ┌───────────────────────────┐
│     Config 模式 (0x00)     │    │  Operational 模式 (0x01)  │
│  - 12 通道全部 Disabled   │    │  - 自动加载槽位配置       │
│  - PIO 状态机停用         │    │  - PIO 激活总线收发       │
│  - 引脚高阻弱下拉         │    └───────────────────────────┘
│  - 安全接收配置与Flash写  │                  ▲
└───────────────────────────┘                  │
      │                                        │
      └─────── profile load / mode run ────────┘
```

固件通过 **三重硬件/软件联锁** 保障电气与逻辑安全：
1. **指令层拦截**：`Config` 模式下拒绝 `TX_RAW_WORD` 并返回 `ERR_MODE_CONFLICT (0x03)`；`Operational` 模式下拒绝擦写 Flash 的 `PROFILE_OP` 子操作（防止 XIP 关中断影响 PIO 实时性）。
2. **协程层冻结**：`ChannelDevice::run()` 在 `Config` 模式下挂起数据收发分支，仅响应控制命令。
3. **引脚与 PIO 硬件锁**：停用 PIO 状态机并将引脚切换为 `Direction::In` 弱下拉，避免总线上出现杂散脉冲。

---

## 六、 16 字节二进制 USB CDC 协议规范

固件与上位机之间全部采用 **16 字节定长小端二进制帧 (`BinaryFrame`)** 通信（4 帧 = 64 字节 USB 全速端点包长，1 字节滑动窗口抗失步自同步）。

### 1. 帧结构定义

| 偏移 (Bytes) | 长度 | 字段 | 类型 | 说明 |
| :---: | :---: | :--- | :--- | :--- |
| **0..1** | 2 | `magic` | `[u8; 2]` | 固定魔数 `[0x41, 0x29]`（ASCII `"A)"`） |
| **2** | 1 | `type_and_ch` | `u8` | 高 4 位为 `frame_type`，低 4 位为 `channel` (0..11)<br>• `0x01`: `ARINC_DATA`（下行遥测数据）<br>• `0x02`: `CMD_ACK`（命令应答）<br>• `0x03`: `ASYNC_EVENT`（异步事件告警）<br>• `0x04`: `CMD_REQ`（上位机控制请求）<br>• `0x05`: `STREAM_TX_DATA`（高吞吐免 ACK 发送流）<br>• `0x06`: `STREAM_CREDIT`（固件信用额度回传） |
| **3** | 1 | `flags` | `u8` | • `CMD_REQ`：操作码 (`Opcode`)<br>• `CMD_ACK` / `ASYNC_EVENT`：状态码 (`AckStatus`)<br>• `ARINC_DATA`：`bit0`=奇偶错、`bit1`=100k 高速（`bit2` 间隙错 / `bit3` 发送回显 / `bit4` 总线故障为协议定义位） |
| **4..5** | 2 | `seq_num` | `u16` (LE) | 请求序号（ACK 原样回传）或遥测单调递增序号 |
| **6..9** | 4 | `payload_0` | `u32` (LE) | `ARINC_DATA` 为微秒级硬件时间戳；控制帧为参数 0 |
| **10..13** | 4 | `payload_1` | `u32` (LE) | `ARINC_DATA` 为 32 位原始 ARINC 字；控制帧为参数 1 |
| **14..15** | 2 | `crc16` | `u16` (LE) | 覆盖字节 `2..13` 的 CRC16-CCITT（多项式 `0x1021`，初值 `0xFFFF`） |

### 2. 操作码 (`Opcode`) 与状态码 (`AckStatus`)

#### 控制操作码 (`CMD_REQ.flags`)
* `0x01` `PING`：心跳回显（原样返回 `payload_0`）。
* `0x02` `SET_CHANNEL_CFG`：配置单通道启停、方向与速率（`payload_0` 低 4 位 nibble）。
* `0x03` `SET_FILTER`：单条过滤操作（`payload_0` 低字节 `0`=清空、`1`=白名单、`2`=黑名单；次低字节为八进制 Label）。
* `0x04` `TX_RAW_WORD`：单字发送（`payload_0` 为 32 位原始 ARINC 字）。
* `0x05` `SET_OPERATING_MODE`：切换模式（`payload_0`: `0`=Config, 非 `0`=Operational）。
* `0x06` `SYNC_CREDITS`：同步通道流控信用基线（ACK 返回 `ceiling` / `free_slots` 与 `total_handled`）。
* `0x07` `CFGBATCH`：12 通道原子批量配置（`payload_0` 含 CH0..7，`payload_1` 含 CH8..11）。
* `0x08` `QUERY_STATUS`：查询运行模式（ACK `channel` 字段）与 12 通道配置掩码。
* `0x09` `PROFILE_OP`：片上 Flash Profile 操作（`channel` 为槽位 `0..3`，`payload_0` 低字节为子操作：`0x00` `LIST`、`0x01` `SAVE`、`0x02` `LOAD`、`0x03` `BOOT`、`0x04` `CLEAR_BOOT`、`0x05` `CLEAR`、`0x06` `CLEAR_ALL`、`0x07` `GET_CHANNELS`、`0x08` `SET_NAME_CHUNK`、`0x09` `GET_NAME_CHUNK`）。
* `0x0A` `REBOOT_TO_BOOTSEL`：应答后延时 100ms 重启进入 RP2350 USB BOOTSEL 模式。
* `0x0B` `ABORT_TX`：原子排空指定通道发送队列与 PIO FIFO，ACK 返回丢弃数 (`payload_0`) 与最新 `total_handled` (`payload_1`)。

#### 应答状态码 (`CMD_ACK.flags`)
* `0x00` `OK`
* `0x01` `ERR_UNKNOWN_CMD`
* `0x02` `ERR_INVALID_PARAM`
* `0x03` `ERR_MODE_CONFLICT`
* `0x04` `ERR_FLASH`
* `0x05` `ERR_BUFFER_FULL`

### 3. 12 通道 4-bit Nibble 编码

`CFGBATCH`、`QUERY_STATUS` 与 `GET_CHANNELS` 将每通道编码为 4-bit nibble：
```text
Bit 0: Enable    (1=启用, 0=禁用)
Bit 1: IsRx      (1=RX, 0=TX)
Bit 2: HighSpeed (1=100 kbps, 0=12.5 kbps)
Bit 3: 保留 (0)
```
`payload_0` 存放 CH0..CH7（低位起始，每通道 4 bit）；`payload_1` 低 16 位存放 CH8..CH11。
