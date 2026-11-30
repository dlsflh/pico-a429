# pico-429: 基于 RP2350 (Pico 2) 纯 PIO 的 12 通道 ARINC 429 通信系统

本项目基于 **纯 Rust** 生态构建，利用 **Raspberry Pi Pico 2 (RP2350)** 的 **3 个硬件 PIO（全部 12 个状态机）** 与 **Embassy 异步中断驱动**，实现高精度、全双工可配置的 **12 通道 ARINC 429** 航空电子总线收发器，并配套高吞吐上位机 CLI 与原生 **Model Context Protocol (MCP)** 服务。

---

## 一、 核心能力与系统重点

1. **12 通道全 PIO 硬件确定性驱动（零 DMA）**
   - 独占 RP2350 全部 `PIO0`–`PIO2` 共 12 个状态机，实现硬件级差分 BPRZ 波形生成与采样，CPU 零软件时序抖动；
   - **32/32 指令常驻共存**：TX 微码（10 条）与 RX 微码（22 条，含 `0b11` 双高故障硬件拦截）一次性装入每块 PIO 内存，支持运行时动态切换任意通道为 `TX` / `RX` / `DISABLED`；
   - 硬件固化 4-bit 字间隙（80 PIO 周期）与双速率分频（**100 kbps** 高速 / **12.5 kbps** 低速）；
   - 纯硬件 8 字深级联 FIFO + 中断 `.await` 驱动，消除 DMA 对齐约束与总线竞态。
2. **16 字节对称二进制协议与 O(1) 硬件过滤**
   - USB CDC-ACM 全双工 16 字节定长二进制帧（`BinaryFrame`，4 帧完美对齐 64B USB 包）+ 半字节查表 CRC16-CCITT；
   - 每通道内置 256-bit（32B RAM）锁无关 `pass_mask` 硬件位图过滤（`1 = 放行`），由上位机从 TOML 声明文件编译并原子提交至固件；
   - 固件零堆内存分配，确定性单核调度。
3. **0 槽位无持久化与自主周期发送 (`CyclicTx`)**
   - 上电固定全 12 路 `Disabled` 静默状态，无片上 Flash 残留配置；通过 `pico429 apply <file.toml>` 声明式下发全板配置（默认自动激活，可加 `--paused` 保持 `Paused`）；
   - 每个 `TX` 通道严格互斥运行于 `FreeTx` 或 `CyclicTx`（每通道最多 `128` 槽位，722 PIO 周期精确时序 + `<= 1` 字在途门控防优先级反转 + `O(log N)` 最小堆与按周期升序错峰），支持 `apply` 后关闭串口（VBUS 供电）或外接 `VSYS` 拔线脱机持续发波，以及 `pico429 update` 无断流热更新。
4. **纯 Rust 高吞吐上位机 + 原生 MCP 服务（`crates/pico429`）**
   - 基于信用额度的闭环动态流控，支撑 100 kbps 物理线速（约 **2,770 words/s**）连续发流不丢包；
   - 12 × 256 零锁原子当前值表（CVT）与 32,768 深度环形历史缓冲；
   - 内置 **12 项 MCP 原子工具**，支持 AI 助手直接执行状态监测、单通道或按角色启停控制、通道配置、流式发流与环回自检（可通过 `--no-mcp` 裁剪为轻量纯 CLI）。

---

## 二、 12 通道硬件引脚分配

| 通道 | 状态机 | Pin A | Pin B | 上电初始态 | 默认速率 |
| :---: | :---: | :---: | :---: | :---: | :---: |
| **CH0** | `PIO0_SM0` | **GP0** (Pin 1) | **GP1** (Pin 2) | Disabled (静默) | High (100k) |
| **CH1** | `PIO0_SM1` | **GP2** (Pin 4) | **GP3** (Pin 5) | Disabled (静默) | High (100k) |
| **CH2** | `PIO0_SM2` | **GP4** (Pin 6) | **GP5** (Pin 7) | Disabled (静默) | High (100k) |
| **CH3** | `PIO0_SM3` | **GP6** (Pin 9) | **GP7** (Pin 10) | Disabled (静默) | High (100k) |
| **CH4** | `PIO1_SM0` | **GP8** (Pin 11) | **GP9** (Pin 12) | Disabled (静默) | High (100k) |
| **CH5** | `PIO1_SM1` | **GP10** (Pin 14) | **GP11** (Pin 15) | Disabled (静默) | High (100k) |
| **CH6** | `PIO1_SM2` | **GP12** (Pin 16) | **GP13** (Pin 17) | Disabled (静默) | High (100k) |
| **CH7** | `PIO1_SM3` | **GP14** (Pin 19) | **GP15** (Pin 20) | Disabled (静默) | High (100k) |
| **CH8** | `PIO2_SM0` | **GP16** (Pin 21) | **GP17** (Pin 22) | Disabled (静默) | High (100k) |
| **CH9** | `PIO2_SM1` | **GP18** (Pin 24) | **GP19** (Pin 25) | Disabled (静默) | High (100k) |
| **CH10** | `PIO2_SM2` | **GP20** (Pin 26) | **GP21** (Pin 27) | Disabled (静默) | High (100k) |
| **CH11** | `PIO2_SM3` | **GP26** (Pin 31) | **GP27** (Pin 32) | Disabled (静默) | High (100k) |

> - Pico 2 物理 **Pin 30** 为硬件 `RUN`（复位脚），`GP23`–`GP25` 未引出至 40-pin 排针，因此 CH11 使用 `GP26` / `GP27`。
> - **免芯片环回自测**：用杜邦线（建议串 220Ω 限流电阻）短接 `GP0 -> GP2`、`GP1 -> GP3`，即可运行 `pico429 bit --tx CH0 --rx CH1`。详见 [硬件手册](docs/HARDWARE_MANUAL.md)。

---

## 三、 工程目录结构

```text
pico-429/
├── Cargo.toml                 # Workspace 根配置、dev 提速策略与 release LTO 配置
├── .cargo/config.toml         # thumbv8m 链接参数、probe-rs runner 与 xtask 别名
├── crates/
│   ├── arinc429-core/         # no_std 核心协议库 (字编码、奇偶校验、位图过滤、16B 帧与 CRC16)
│   ├── firmware/              # RP2350 Embassy 固件 (PIO 微码、12 通道驱动、CyclicTx 调度器、USB CDC)
│   └── pico429/               # 纯 Rust 上位机 CLI、高吞吐流控引擎、CVT 与可选 MCP 服务
├── xtask/                     # 零依赖自动化构建、cargo-machete 依赖检查与双模式烧录工具
├── profiles/                  # 12 通道 TOML 声明式配置模板
└── docs/
    ├── HARDWARE_MANUAL.md     # 硬件引脚、收发器接线与环回测试手册
    └── USER_GUIDE.md          # 编译烧录、CLI/TOML 手册、MCP 集成与 16B 二进制协议规范
```

---

## 四、 快速上手

### 1. 直接下载预编译构件（免 Rust 环境）

前往 [GitHub Releases](https://github.com/dlsflh/pico-a429/releases) 下载对应平台包：
- **RP2350 固件**：`pico429-v*-rp2350.uf2`（按住 **BOOTSEL** 插入 USB，拖入出现的磁盘即可）
- **上位机 `pico429`**：支持 Windows (`x86_64`)、Linux (`x86_64`)、macOS (`arm64` / `x64`)

### 2. 从源码构建、调试与烧录（`cargo xtask`）

项目通过零外部依赖的 `cargo xtask` 统一管理构建与烧录（编译前自动运行 `cargo-machete` 检查冗余依赖，安装：`cargo install cargo-machete --locked`）：

```bash
# 1. 冗余依赖检查与清理
cargo xtask deps check
cargo xtask deps fix

# 2. 固件：dev 默认开启 debug-rtt (SWD + RTT)，release 默认关闭调试 (量产净版)
cargo xtask fw debug                   # [有调试] dev 编译 + probe-rs 烧录并挂载 RTT 日志
cargo xtask fw flash                   # [无调试] release 编译 + 自动触发 bootsel + picotool 烧录重启
cargo xtask fw build --release --uf2   # 仅编译 release 无调试版并导出 pico429.uf2

# 3. 宿主机测试与安装
cargo xtask host test                  # 运行 core + host 全量单元测试
cargo xtask host build --no-mcp        # 纯 CLI 快速编译（跳过 MCP 依赖，冷编译提速近 3 倍）
cargo xtask host install               # 安装 pico429 到全局 ~/.cargo/bin
cargo xtask ci                         # 依赖扫描 + 测试 + 双模式固件校验
```

> 详细手动编译步骤（`cargo build` / `picotool`）与命令参数见 [软件使用手册](docs/USER_GUIDE.md)。

### 3. 上位机常用命令

```bash
pico429 status                                          # 探测串口并查询 12 通道状态 (Disabled/Paused/Active)
pico429 set CH0 tx high                                 # 配置 CH0 为 100k TX（默认进 Paused 静默态）
pico429 set CH1 rx high --run                           # 配置 CH1 为 100k RX 并一步激活为 Active
pico429 run                                             # 激活全部已配置通道（支持 run tx / run rx / run CH0）
pico429 stop CH0                                        # 立即清空 CH0 发送队列并暂停回 Paused
pico429 reset                                           # 清空全部通道配置回 Disabled 并重置 pass_mask
pico429 apply profiles/cyclic_bench.toml                # 下发 TOML 配置与周期表并立即激活 (加 --paused 保持静默)
pico429 update -c CH0 --slot 0 --raw 0xE048D093         # 周期发送期间无断流原地热更新槽位载荷
pico429 bit --tx CH0 --rx CH1 --count 20                # 硬件环回 BIT 自检
pico429 send -c CH0 --label 310 --data 0x1234 --sdi 1 --ssm 3 --parity odd
pico429 send -c CH0 --raw 0xE048D013 -n 10000           # 批量流控注入 (FreeTx 模式)
pico429 listen -c CH1 -n 100                            # 实时监听总线上行帧
pico429 bootsel                                         # 免按键软件重启进 USB BOOTSEL 模式
```

### 4. 启动原生 MCP 服务器（12 项工具）

在 Claude Desktop、Cursor 或 Antigravity 的 `mcpServers` 中配置（需已安装含默认 `mcp` 特性的 `pico429`）：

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

配置后 AI 助手即可直接调用设备状态查询、单通道/按角色运行与启停重置、通道配置、单字/流式发送、中止清队、环形缓冲读取、CVT 瞬时查询及闭环 BIT 自检等 **12 项硬件级工具**。
