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

所有通道参数均强制使用大小写不敏感的 `CH0`–`CH11`（拒绝纯数字）。

```bash
# 1. 状态查询与通道级启停重置（省略目标默认作用于全部 12 路；支持 tx/rx 或 CHx...）
pico429 status                          # 查询全 12 路状态 (Disabled/Paused/Active) 与过滤标记
pico429 status rx                       # 仅查询 RX 通道状态
pico429 run                             # 激活全部已配置非 Disabled 通道进入 Active
pico429 run tx                          # 仅激活已配置为 TX 的通道
pico429 stop CH0 CH2                    # 立即停用 CH0/CH2 并清空待发队列回 Paused（保留配置）
pico429 reset rx                        # 清空 RX 通道配置回 Disabled 并重置 pass_mask 为全放行
pico429 reset                           # 清空全部 12 路回 Disabled

# 2. 通道配置（默认进入 Paused 静默态；加 --run 一步激活）
pico429 set CH0 tx high                 # 配置 CH0 为 100k TX (Paused)
pico429 set CH1 rx low --run            # 配置 CH1 为 12.5k RX 并立即激活 (Active)
pico429 set CH2 disabled                # 停用指定通道

# 3. TOML 配置下发与脱机自主周期发送 (`CyclicTx`)
pico429 apply profiles/cyclic_bench.toml         # 下发全板配置与周期表，并默认自动激活所有非 Disabled 通道
pico429 apply profiles/cyclic_bench.toml --paused # 仅下发至 Paused 静默态，等待手动 `pico429 run`
pico429 update -c CH0 --slot 0 --raw 0xE048D093  # 运行期原地热更新槽位 0 载荷（支持 --raw 或 -l/-d 编码）

# 4. 自由发送 (`FreeTx`) 与实时监听（发送通道必须处于 Active FreeTx）
pico429 send -c CH0 --label 310 --data 0x1234 --sdi 1 --ssm 3 --parity odd
pico429 send -c CH0 --raw 0xE048D013 -n 10000    # 批量流式注入（可选 --rate <HZ>，默认按硬件速率）
pico429 listen -c CH1 -n 100 --timeout 10        # 省略 -c 则同时监听全 12 通道

# 5. 硬件环回闭环自检 (BIT)
# count <= 8 时验证 8 组基准航电向量；count > 8 时额外追加 count 帧全速流式闭环校验
pico429 bit --tx CH0 --rx CH1 --speed high --count 1000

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

### 2. MCP 工具清单（12 项原子工具）

所有 MCP 工具入参与返回通道字段统一采用 `"CH0"`–`"CH11"` 字符串：

1. `pico429_get_status`：查询固件连通性及 12 通道三态状态（`active`/`paused`/`disabled`）、方向、速率、过滤标记与缓冲统计。
2. `pico429_run_channels`：按范围（`"all"`/`"tx"`/`"rx"`）或通道列表（`["CH0", ...]`）激活 `Paused` 通道。
3. `pico429_stop_channels`：立即停止指定通道、清空发送队列并回退至 `Paused`。
4. `pico429_reset_channels`：将指定通道清空回 `Disabled` 并重置 `pass_mask` 为全放行。
5. `pico429_configure_channels`：批量配置指定通道方向、速率及可选 `run: bool`（默认 `false` 保持 `Paused`）。
6. `pico429_send_word`：编码并发送单帧 ARINC 429 航电字（目标需为 `Active TX`）。
7. `pico429_stream_send`：按信用流控持续注入字流；超出超时时间自动转后台任务继续执行。
8. `pico429_stream_status`：查询后台流式发送任务的当前状态与已发字数。
9. `pico429_abort_stream`：中止通道发流任务并向固件下发 `ABORT_TX` 排空队列与硬件 FIFO。
10. `pico429_fetch_telemetry`：从上位机 32,768 深度环形缓冲区分页读取最近接收帧（支持 Label 过滤）。
11. `pico429_get_latest_labels`：从当前值表（CVT）$O(1)$ 无锁读取指定通道各 Label 最新值。
12. `pico429_run_bit`：配置测试通道对、重置 RX 过滤掩码并仅激活测试对运行闭环自检。

---

## 四、 12 通道 TOML 配置文件规范

上位机使用全板声明式 TOML 配置 12 通道（未写出的通道默认补全为 `Disabled` + 全放行），过滤规则仅在 TOML 中定义并由上位机编译为 256-bit `pass_mask`：

```toml
description = "Avionics Flight Bench"

[channel.CH0]
direction = "TX"
speed = "high"

# 可选：为 TX 通道配置固件自主周期发送（每通道最多 128 条；总占用 <= 95% 物理线速）
[[channel.CH0.cyclic]]
raw = "0xE048D013"
period_ms = 20          # 50 Hz（高速最小 0.380 ms，低速最小 3.040 ms）

[channel.CH1]
direction = "RX"
speed = "high"
filter_mode = "whitelist"
labels = ["310", "203", "001"]

[channel.CH2]
direction = "RX"
speed = "low"
filter_mode = "blacklist"
labels = ["377"]

[channel.CH3]
direction = "RX"
speed = "high"
filter_mode = "none"
labels = []
```

* 通道键名强制为 `[channel.CH0]`–`[channel.CH11]`（大小写不敏感，拒绝纯数字 `[channel.0]` 与重复键）。
* `direction`：`"TX"`、`"RX"`、`"Disabled"`（未列出的通道默认为 `"Disabled"`）。
* `speed`：`"high"`（100 kbps）、`"low"`（12.5 kbps）。
* `filter_mode`：`"none"`（全放行，默认）、`"whitelist"`（白名单）、`"blacklist"`（黑名单）；仅允许用于 `RX` 通道。
* `labels`：八进制 Label 字符串数组（`000`–`377`，支持 `"0o"`/`"0O"` 前缀）。
* `[[channel.CHx.cyclic]]`：仅允许用于 `TX` 通道（最多 `128` 条），包含 `raw`（32 位 hex 或十进制）与 `period_ms`（正浮点数，精确 722 PIO 周期下高速 `word_time = 361 us` / 低速 `2888 us`，单通道累计占用不得超过 `95%`，即高速 `<= 2631.58 Hz` / 低速 `<= 328.95 Hz`）。
* **脱机发波供电说明**：`apply` 激活后直接关闭串口即可持续发波（USB VBUS 供电）；如需物理拔除 USB 线独立运行，请确保通过板载 `VSYS` 引脚提供外部 5V 供电。

---

## 五、 单通道三态状态机与安全联锁

```text
                       set CHx <tx|rx> / apply --paused
  Disabled  ──────────────────────────────────────────────────────▶  Paused
     ▲                                                                 │  ▲
     │                                                      run / apply│  │ stop (立即清普通队列，保留周期表)
     │                                                                 ▼  │
     └────────────────────────────── reset ──────────────────────────  Active
```

固件通过以下硬件与协议联锁保障总线安全：
1. **0 槽位静默上电**：上电固定全 12 路处于 `Disabled`（PIO 停用、引脚高阻弱下拉），不保留跨重启配置，防止误发。
2. **`FreeTx` 与 `CyclicTx` 严格互斥**：配置了 `[[channel.CHx.cyclic]]` 的 TX 通道锁定为 `CyclicTx` 自主周期调度模式（`<= 1` 字硬件在途门控防止低频阻塞高频，周期升序错峰消除启动黑屏），拒绝 `send` / `STREAM_TX_DATA` / `ABORT_TX` 并返回 `ERR_CYCLIC_MODE (0x06)`；普通 `TX` 通道运行于 `FreeTx` 模式，仅允许在 `Active` 态接受上位机发包。
3. **运行期热更新 (`update`)**：仅允许在 `CyclicTx` 通道原地替换 `raw_word`，不停止 PIO、不重排周期与相位，并在跨 Label 覆盖时发出告警。

---

## 六、 16 字节二进制 USB CDC 协议规范

固件与上位机之间全部采用 **16 字节定长小端二进制帧 (`BinaryFrame`)** 通信（4 帧 = 64 字节 USB 全速端点包长，1 字节滑动窗口抗失步自同步）。

### 1. 帧结构定义

| 偏移 (Bytes) | 长度 | 字段 | 类型 | 说明 |
| :---: | :---: | :--- | :--- | :--- |
| **0..1** | 2 | `magic` | `[u8; 2]` | 固定魔数 `[0x41, 0x29]`（ASCII `"A)"`） |
| **2** | 1 | `type_and_ch` | `u8` | 高 4 位为 `frame_type`，低 4 位为 `channel` (`0..=11`，`0x0F` 表示全部通道)<br>• `0x01`: `ARINC_DATA`（下行遥测数据）<br>• `0x02`: `CMD_ACK`（命令应答）<br>• `0x03`: `ASYNC_EVENT`（异步事件告警）<br>• `0x04`: `CMD_REQ`（上位机控制请求）<br>• `0x05`: `STREAM_TX_DATA`（高吞吐免 ACK 发送流）<br>• `0x06`: `STREAM_CREDIT`（固件信用额度回传） |
| **3** | 1 | `flags` | `u8` | • `CMD_REQ`：操作码 (`Opcode`)<br>• `CMD_ACK` / `ASYNC_EVENT`：状态码 (`AckStatus`)<br>• `ARINC_DATA`：`bit0`=奇偶错、`bit1`=100k 高速（`bit2` 间隙错 / `bit3` 发送回显 / `bit4` 总线故障为协议定义位） |
| **4..5** | 2 | `seq_num` | `u16` (LE) | 请求序号（ACK 原样回传）或遥测单调递增序号 |
| **6..9** | 4 | `payload_0` | `u32` (LE) | `ARINC_DATA` 为微秒级硬件时间戳；控制帧为参数 0 |
| **10..13** | 4 | `payload_1` | `u32` (LE) | `ARINC_DATA` 为 32 位原始 ARINC 字；控制帧为参数 1 |
| **14..15** | 2 | `crc16` | `u16` (LE) | 覆盖字节 `2..=13` 的 CRC16-CCITT（多项式 `0x1021`，初值 `0xFFFF`） |

### 2. 操作码 (`Opcode`) 与状态码 (`AckStatus`)

#### 控制操作码 (`CMD_REQ.flags`)
* `0x01` `PING`：心跳回显（原样返回 `payload_0`）。
* `0x02` `SET_CHANNEL_CFG`：配置单通道方向、速率及可选激活（`payload_0` 低 4 位 nibble，`payload_1` bit 0 为 `auto_run`）。
* `0x03` `RESET_PASS_MASK`：单帧重置单通道（`channel = 0..=11`）或全 12 路（`channel = 0x0F`）的 `pass_mask` 为全放行。
* `0x04` `TX_RAW_WORD`：单字发送（`payload_0` 为 32 位原始 ARINC 字；目标需 `Active TX`）。
* `0x05` `CTRL_CHANNELS`：按 12-bit `channel_mask` (`payload_0[0..=11]`) 控制通道启停重置（`payload_1`: `0=Stop`, `1=Run`, `2=Reset`）。
* `0x06` `SYNC_CREDITS`：同步通道流控信用基线（ACK 返回 `ceiling` / `free_slots` 与 `total_handled`）。
* `0x07` `CFGBATCH`：12 通道批量配置（`payload_0` 含 CH0..=7，`payload_1` 低 16 位含 CH8..=11，每路 `bit 3` 为 `auto_run`）。
* `0x08` `QUERY_STATUS`：查询 12 通道配置/三态掩码（`payload_0` 与 `payload_1[0..=15]`）及每通道标志掩码（`payload_1[16..=27]`：RX 为 `is_masked`，TX 为 `is_cyclic`）。
* `0x0A` `REBOOT_TO_BOOTSEL`：应答后延时 100ms 重启进入 RP2350 USB BOOTSEL 模式。
* `0x0B` `ABORT_TX`：原子排空指定 `FreeTx` 通道发送队列与 PIO FIFO，ACK 返回丢弃数 (`payload_0`) 与最新 `total_handled` (`payload_1`)；命中 `CyclicTx` 返回 `ERR_CYCLIC_MODE`。
* `0x0D` `ADD_CYCLIC_TX`：向 `Tx + Paused` 通道追加周期字（`payload_0 = period_us`, `payload_1 = raw_word`），校验 95% 整数 `ppm` 带宽并返回 `(slot_idx, cyclic_len)`。
* `0x0E` `UPDATE_CYCLIC_TX`：在 `Tx + CyclicTx`（`Active`/`Paused`）下原地替换 `payload_0 = slot_idx` 为 `payload_1 = new_raw_word`，ACK `payload_1` 返回 `old_raw_word`。
* `0x0F` `QUERY_CYCLIC_STATUS`：无锁查询单通道 (`CH0..=CH11`) 周期槽位数量与单字耗时 (`cyclic_len`, `word_time_us`)。
* `0x10..=0x13` `SET_PASS_MASK_0..=3`：4 帧分块上传指定通道 256-bit `pass_mask`（每帧携带 2 个 `u32` 字，集齐 4 帧后批量写入固件 `PASS_MASKS[ch]`）。

#### 应答状态码 (`CMD_ACK.flags`)
* `0x00` `OK`
* `0x01` `ERR_UNKNOWN_CMD`
* `0x02` `ERR_INVALID_PARAM`
* `0x03` `ERR_MODE_CONFLICT`
* `0x05` `ERR_BUFFER_FULL`
* `0x06` `ERR_CYCLIC_MODE`

### 3. 12 通道 4-bit Nibble 编码

`CFGBATCH` 与 `QUERY_STATUS` 将每通道编码为 4-bit nibble：
```text
Bit 0: Enable    (1=启用, 0=Disabled)
Bit 1: IsRx      (1=RX, 0=TX)
Bit 2: HighSpeed (1=100 kbps, 0=12.5 kbps)
Bit 3: IsActive  (1=Active, 0=Paused; Enable==0 时强置 0)
```
`payload_0` 存放 `CH0..=CH7`（低位起始，每通道 4 bit）；`payload_1[0..=15]` 存放 `CH8..=CH11`。
