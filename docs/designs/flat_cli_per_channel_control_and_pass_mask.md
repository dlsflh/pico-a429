# Pico-429 扁平化控制、单通道启停、单槽位 Flash 与 `pass_mask` 过滤设计

*   **Author:** lihan
*   **Status:** Approved
*   **Date:** 2026-11-26

--------------------------------------------------------------------------------

## Overview

本设计重构 `pico429` 上位机 CLI、TOML 配置文件、MCP 服务接口以及 RP2350 固件状态机与过滤协议，将目前嵌套繁杂、全局耦合且存在隐藏状态冲突的控制面收拢为四个一致的抽象：

1. **扁平动词 CLI 与角色/通道寻址**：使用 `status`、`run`、`stop`、`reset`、`set` 等顶层动词取代多层 `config` 子命令；控制动词默认作用于全部 12 个通道，并支持按角色（`tx`/`rx`）或显式通道列表（`CH0`–`CH11`）精准作用。
2. **全链路 `CH0`–`CH11` 标识**：在 CLI 参数、状态报表、TOML 配置键（`[channel.CHx]`）与 MCP 工具参数中统一使用大小写不敏感的 `CH0`–`CH11`，拒绝纯数字通道号与旧版格式。
3. **三态独立生命周期（`Disabled` / `Paused` / `Active`）**：将“通道参数配置”与“物理总线驱动启停”解耦，使 `stop` 仅暂停收发而保留通道配置、`reset` 清空配置回 `Disabled`，并保证只有 `run`/`stop` 会实际驱动或关闭物理引脚输出。
4. **单槽位 Flash 与 TOML 专属 `pass_mask` 过滤**：将 4 槽位 Flash 精简为单个持久化槽位（同步升级 `PROFILE_MAGIC` 清空旧版记录）；删除命令行与 `listen` 端 Label 过滤命令，固件过滤模型简化为由上位机从全板 TOML 编译并原子下发的 256-bit `pass_mask`。

## The Problem

当前实现虽然已经具备 12 通道收发、Flash 持久化与硬件过滤能力，但在实际调试与操作中暴露出以下工程与交互问题：

1. **上位机命令层级深且模态命名混淆**：配置通道和启停总线分散在 `config mode`、`config channel`、`config filter`、`config profile` 等多层子命令下；其中用 `config mode config` 表示“保留通道配置但暂停总线”容易让操作者误解是在修改配置还是停机，且缺乏直接按 `TX`/`RX` 角色或单通道启停的能力，也缺少一键清空 12 路配置的指令。
2. **通道编号与数值参数容易混淆**：命令行、状态表与 TOML 均使用裸数字 `0`–`11` 表示通道，在同时出现八进制 Label、19-bit 数据和发送帧数的命令中（如 `send`、`bit`、`stream`）缺乏直观区分度。
3. **配置命令与硬件驱动边界不清**：`send`、`stream` 与 `config profile apply` 都会隐式切换全局运行态，难以保证“先安全配好引脚与参数、再显式统一下发 `run` 启动物理总线”的台架操作习惯。
4. **Flash 4 槽位引入过量复杂度**：由于本设备依赖上位机收发业务数据、不存在完全脱离上位机长期运行的场景，4 个独立槽位、32 字节名称分片传输（`SET_NAME_CHUNK`/`GET_NAME_CHUNK`）以及 10 个 `PROFILE_OP` 子操作增加了固件与协议代码体积，却没有对应的使用收益。
5. **固件过滤状态冗余且易产生顺序/状态错误**：
   - 固件维护 `FilterMode`（全放行 / 白名单 / 黑名单）与 `FilterError::ModeMismatch`，切换黑白名单必须先清空；
   - 必须先将通道设为 `RX` 才能下发过滤规则（否则报错 `ERR_INVALID_PARAM`）；
   - 单个 Label 需要一次 USB 往返，多规则配置耗时且易留存历史规则；
   - 固件侧在 `channel.rs` 全局互斥锁与 `ChannelDevice` 任务内部保留了两份过滤器副本，依赖异步消息同步，且与命令行增量参数耦合。

## Goals

*   **扁平直观的控制面**：`status`、`run`、`stop`、`reset` 成为顶层动词；支持缺省全通道、`tx`/`rx` 角色过滤或一个或多个 `CHx` 目标；新增 `set <CHx...> <tx|rx|disabled> [high|low] [--run]`。
*   **严格统一的通道标识**：CLI、TOML `[channel.CHx]` 与 MCP 接口统一采用大小写不敏感 `CH0`–`CH11`，拒绝纯数字并给出明确报错提示。
*   **安全明确的通道三态模型**：`set`、`profile apply`、`profile load` 以及上电 Flash 自动加载仅写入配置并默认进入 `Paused`，所有配置命令（`set` / `profile apply` / `profile load`）均支持显式 `--run` 一步激活；常规控制由 `run`/`stop` 驱动硬件物理启停；`stop` 立即排空发送队列回到 `Paused`；`send`/`stream` 遇到 `Paused` 或 `Disabled` 的发送通道立即报错退出；`reset` 清空配置为 `Disabled` + 全放行。
*   **极简固件过滤与零双份漂移**：删除 CLI 与 `listen` 过滤；硬件过滤统一在全板 12 通道 TOML 中定义（未写出的通道默认为 `DISABLED`），由上位机编译为 256-bit `pass_mask`（1=放行）并原子下发至固件单份无锁存储。
*   **单槽位 Flash 安全切换**：Flash 精简为单槽位存储（去掉槽位索引与名称分片），通过升级 `PROFILE_MAGIC` 自动作废旧格式记录，并通过硬件真实停机掩码保证擦写 Flash 关中断期间全总线绝对静默；上电自启加载进 `Paused` 安全基态。

## Non-Goals

*   **不保留任何向后兼容性**：不兼容纯数字通道参数、不兼容旧 `[channel.0]` TOML 键名、不迁移旧版 Flash Profile 记录、不保留旧 `config` 嵌套子命令别名。
*   **不将硬件过滤完全移至上位机执行**：12 路 100 kbps 满载接收总吞吐可达 533.3 KB/s（约 33,333 帧/秒），保留固件端 O(1) 位图丢帧以保护 USB 1.1 Full Speed 带宽。
*   **不做 `stop` 等待队列排空**：不实现阻塞等待 128 深度队列发完的 `Draining` 状态（低速下最坏阻塞近 400 ms），`stop` 直接复用立即清队机制。
*   **不做局部 TOML 补丁叠加**：TOML 始终完整描述整板 12 个通道的预期状态。
*   **不彻底移除 Flash 持久化**：保留单个槽位以维持单方案断电保存与自启动能力。

## Open Questions

当前阶段无未决开放问题（`profile apply`/`load` 与开机自启已确定默认进入 `Paused`，`apply`/`load` 可通过 `--run` 一步激活）。

## Critical User Journeys (CUJs)

### CUJ 1: 通道配置与物理启停严格分离

*   **Given**：设备通过 USB 连接电脑，全部 12 路处于出厂 `Disabled` 状态。
*   **When**：操作者执行 `pico429 set CH0 tx high` 和 `pico429 set CH1 rx high`，随后查询 `pico429 status`，接着尝试 `pico429 send -c CH0 -l 310 -d 0x123`，再执行 `pico429 run` 并重发单字，最后执行 `pico429 stop CH0`。
*   **Then**：
    - `set` 完成后 `status` 显示 `CH0` 为 `Paused (TX, 100k)`、`CH1` 为 `Paused (RX, 100k)`，物理引脚保持高阻弱下拉；
    - 未 `run` 前执行 `send` 立即报错提示通道处于 `Paused`；
    - `run` 后两路均进入 `Active` 并正常收发；
    - `stop CH0` 后 `CH0` 立即清空待发队列并回到 `Paused`，而 `CH1` 仍保持 `Active`。

### CUJ 2: 按角色批量控制与全清空重置

*   **Given**：`CH0`、`CH2` 配置为 `TX`（Active），`CH1`、`CH3` 配置为 `RX`（Active）。
*   **When**：操作者执行 `pico429 stop tx`，查看 `pico429 status rx`，随后执行 `pico429 reset rx`，最后执行 `pico429 reset`。
*   **Then**：
    - `stop tx` 仅暂停 `CH0`、`CH2` 为 `Paused`，`CH1`、`CH3` 保持 `Active`；
    - `status rx` 仅展示 `CH1`、`CH3` 的状态行；
    - `reset rx` 将 `CH1`、`CH3` 重置为 `Disabled` 并清除其过滤掩码，`CH0`、`CH2` 保留 `TX` 配置；
    - 不带参数的 `reset` 将全部 12 路恢复为 `Disabled` 与默认全放行。

### CUJ 3: 全板 TOML 加载与 256-bit `pass_mask` 硬件过滤

*   **Given**：操作者编写了包含 `[channel.CH0]`（TX）和 `[channel.CH1]`（RX，`filter_mode = "whitelist"`，`labels = ["310", "203"]`）的 TOML 文件，未列出 `CH2`–`CH11`。
*   **When**：操作者执行 `pico429 profile apply bench.toml`（随后执行 `pico429 run`，或直接 `pico429 profile apply bench.toml --run`）。
*   **Then**：
    - 上位机校验无重复键、无非法字段后，在本地将 `CH1` 编译为仅 `0o310`/`0o203` 位为 1 的 256-bit `pass_mask`，将其他未过滤通道与 `CH2`–`CH11`（`DISABLED`）重置为全 1 掩码；
    - 不加 `--run` 时，12 路先写入 RAM 并保持在 `Paused` 安全态；执行 `run`（或带 `--run`）后才激活硬件；
    - 激活后仅匹配 `pass_mask` 的帧上传至 USB，且 `status` 中 `CH1` 显示已启用过滤标识。

### CUJ 4: 单槽位 Flash 持久化与旧记录安全作废

*   **Given**：开发板 Flash 中可能残留旧版本多槽位（`0x4239`）数据，且当前 `CH0` 正在 `Active` 发流。
*   **When**：操作者停止运行后执行 `pico429 profile save`，随后重新上电开发板。
*   **Then**：
    - 旧版 `0x4239` 数据在上电校验时因魔数不匹配被安全视为空槽，不会错误应用全零掩码；
    - 写入 Flash 前确保全部硬件 PIO 已停止（`HARDWARE_RUNNING_MASK == 0`），避免 XIP 关中断与高速 RX FIFO 发生溢出竞态；
    - 重新上电后固件自动从单槽位加载 12 路方向/速率/过滤掩码进 `Paused` 安全态（引脚保持高阻静默，若未保存或已执行 `profile clear` 则全通道保持 `Disabled`），上位机可直接执行 `pico429 run` 启动总线，无需重新下发配置文件。

### CUJ 5: MCP 智能体协同控制

*   **Given**：AI 编程助手通过 `pico429 mcp serve` 连接设备。
*   **When**：AI 调用 MCP 状态查询、设置 `"CH0"`/`"CH1"` 通道、启动通道并执行环回 BIT 自检。
*   **Then**：MCP 工具统一接收并输出 `"CH0"`–`"CH11"` 字符串与 `active`/`paused`/`disabled` 状态，行为规则与 CLI 严格一致（`Paused` 状态下发流报错，必须先启动通道）。

--------------------------------------------------------------------------------

## Technical Plan (Architecture)

本方案在不改变 16 字节对称二进制帧 (`BinaryFrame`) 外层格式的前提下，通过位段复用、指令码分段与单份无锁存储完成架构收敛。

### 1. 系统控制与数据流向

```text
┌────────────────────────────────────────────────────────────────────────────┐
│ 上位机 pico429 (CLI / TOML / MCP)                                          │
│  • 严格通道解析: ChannelId ("CH0".."CH11", 大小写不敏感, 拒绝纯数字)       │
│  • 动词: status / run / stop / reset [tx|rx|CHx...] , set <CHx...> ...    │
│  • TOML 编译器: [channel.CHx] + filter_mode/labels ─▶ [u32; 8] pass_mask   │
└───────────────────────────────┬────────────────────────────────────────────┘
                                │ 16B BinaryFrame (USB CDC-ACM)
                                ▼
┌────────────────────────────────────────────────────────────────────────────┐
│ 固件 usb_service.rs (cmd_dispatch_task)                                    │
│  • CTRL_CHANNELS (0x05): 按 12-bit 掩码执行 Stop / Run / Reset             │
│  • SET_PASS_MASK (0x10..=0x13): 4 帧(64B)拼装 256-bit pass_mask 并批量写入 │
│  • PROFILE_OP (0x09): 单槽位 Save / Load(->Paused) / Clear / Status        │
│    └─ Flash 写入前强制校验 HARDWARE_RUNNING_MASK == 0                      │
└───────────┬──────────────────────────────────────────┬─────────────────────┘
            │ 控制消息 / 原子快照                      │ 校验 & 持久化
            ▼                                          ▼
┌──────────────────────────────────────┐   ┌─────────────────────────────────┐
│ channel.rs (单一真理源)               │   │ flash_storage.rs (单槽位 A/B)   │
│  • RUNTIME_CHANNEL_CONFIG: [AtomicU8] │   │  • PROFILE_MAGIC = 0x423A       │
│    bit0=en, bit1=rx, bit2=hs, bit3=active │  • 存储 directions/speeds/      │
│  • PASS_MASKS: [[AtomicU32; 8]; 12]  │   │    pass_masks (无独立自启开关)   │
│  • HARDWARE_RUNNING_MASK: AtomicU16  │   └─────────────────────────────────┘
└───────────┬──────────────────────────┘
            │ 12 路独立协程驱动
            ▼
┌────────────────────────────────────────────────────────────────────────────┐
│ ChannelDevice (PIO0..PIO2, 12 状态机)                                      │
│  • 运行门控: self.active && self.direction != Disabled                     │
│  • Stop: 停 SM -> 清 HW FIFO -> 排空 SW TX 队列 -> 清 HARDWARE_RUNNING_MASK │
│  • RX 热路径: 读取 PASS_MASKS[ch][word] 1 次原子读，零锁 O(1) 过滤         │
└────────────────────────────────────────────────────────────────────────────┘
```

### 2. 协议与核心模型变更 (`crates/arinc429-core`)

1. **零开销单通道 4-bit Nibble 编码**（复用现有保留位 `bit 3`）：
   - `bit 0`: `enable`（`1 = TX/RX`，`0 = Disabled`）
   - `bit 1`: `is_rx`（`1 = RX`，`0 = TX`）
   - `bit 2`: `high_speed`（`1 = 100 kbps`，`0 = 12.5 kbps`）
   - `bit 3`: `is_active`（`1 = Active`，`0 = Paused`；当 `enable == 0` 时强制为 `0`）
2. **`QUERY_STATUS (0x08)` 应答扩充（零额外帧）**：
   - `payload_0`: `CH0..=CH7` 的 4-bit nibble；
   - `payload_1[0..=15]`: `CH8..=CH11` 的 4-bit nibble；
   - `payload_1[16..=27]`: 12-bit `filter_non_default_mask`（对应位为 `1` 表示该通道 `pass_mask != [0xFFFF_FFFF; 8]`），供 `status` 直接显示 `ALL` / `MASKED`；
   - `ack.channel` 置 `0`（移除全局 `OperatingMode`）。
3. **通道控制指令 `CTRL_CHANNELS (0x05)`**（取代原 `SET_OPERATING_MODE`）：
   - `payload_0`: 12-bit `channel_mask`（`bit i = 1` 表示作用于 `CHi`）；
   - `payload_1`: 动作码（`0 = Stop/Pause`，`1 = Run/Active`，`2 = Reset` 至 `Disabled + 100k + pass_mask 全 1` 且 `is_active = 0`）。
   - 对于显式指定的 `CHx` 执行 `Run`，若目标通道为 `Disabled` 则返回 `ERR_MODE_CONFLICT`；全局/按角色执行 `Run` 时仅针对匹配且非 `Disabled` 的通道置位掩码。
4. **4 帧分块上传 `pass_mask` (`0x10..=0x13`) 与快速重置 (`0x03`)**：
   - 由于 `BinaryFrame` 的 `payload_0 + payload_1` 恰好为 64 bits，采用连续 4 个操作码 `SET_PASS_MASK_0..=3`（`0x10..=0x13`，`chunk_idx = opcode & 0x03`），每帧携带 `[u32; 2]` 纯掩码载荷，4 帧（64B，正好 1 个 USB 包）即可写满 256 bits。
   - 固件在 `usb_service.rs` 中暂存 `(staged_ch, chunk_mask, [u32; 8])`，当 `chunk_mask == 0b1111` 时一次性批量写入 `PASS_MASKS[ch]`；若收到 `chunk 0` 或通道切换则重置暂存状态，防止半残规则生效。
   - 将原 `0x03` 改为 `RESET_PASS_MASK`：定义 `ALL_CHANNELS_ID: u8 = 0x0F`，单帧在 `channel = 0..=11` 时重置指定通道、在 `channel = 0x0F` 时重置全部 12 路的 `pass_mask` 为 `[0xFFFF_FFFF; 8]`。
5. **精简 `filter.rs` 与 `ProfileRecord`**：
   - 移除 `FilterMode`（`AcceptAll`/`Whitelist`/`Blacklist`）与 `FilterError::ModeMismatch`，固件/核心层仅保留纯 `[u32; 8]` 位图语义（默认全 `1`）。
   - `ProfileRecord` 升级魔数 `PROFILE_MAGIC = 0x423A`（作废旧 `0x4239` 记录），移除 `slot`、`name: [u8; 32]` 与 `filter_modes: [u8; 12]`，保留 `magic`、`is_valid`、`directions`、`speeds`、`filter_bitmaps: [[u32; 8]; 12]` 与 `crc16`（512 字节定长不变）。

### 3. 固件三态控制、Flash 互锁与单份过滤存储 (`crates/firmware`)

1. **消除双份过滤副本**：删除 `RUNTIME_CHANNEL_FILTERS` 互斥锁与 `ChannelDevice.filter` 成员变量，在 `channel.rs` 中改用单份 `PASS_MASKS: [[AtomicU32; 8]; 12]`（384B RAM）。接收热路径只需 1 次无锁 `Ordering::Relaxed` 读字判断。
2. **三态运行门控与硬件静默屏障 (`HARDWARE_RUNNING_MASK`)**：
   - 删除全局 `OperatingMode`、`GLOBAL_OPERATING_MODE` 与 `is_config_mode()`。
   - `ChannelDevice::run()` 改为严格检查 `self.active && self.direction != ChannelDirection::Disabled`。
   - `ChannelDevice` 在每次启停/重配硬件（`self.sm.set_enable(true/false)`）时同步维护 `HARDWARE_RUNNING_MASK: AtomicU16`；`stop` / `reset` 执行 `pause()` 后立即排空 `CHANNEL_TX_QUEUES[ch]` 并更新 `DROPPED_TX_WORDS` 与 `CREDIT_DIRTY_MASK`，再清除运行位并触发完成信号。
   - 写 Flash 操作（`SAVE` / `CLEAR`）在进入 `write_flash_inner_rom`（关全局中断）前严格检查 `HARDWARE_RUNNING_MASK.load(Acquire) == 0`，若有任意通道仍在 `Active` 状态则直接返回 `ERR_MODE_CONFLICT`，彻底消除 XIP 关中断与 RX FIFO 溢出竞态。
3. **单槽位 `PROFILE_OP` 与安全上电加载**：
   - `flash_storage.rs` 保留 A/B 双扇区掉电保护机制，但仅存储 1 套配置（移除 4 槽位偏移计算、名称分片与独立 `boot` 开关）。
   - `PROFILE_OP (0x09)` 精简为：`0x00 STATUS`、`0x01 SAVE`、`0x02 LOAD`、`0x03 CLEAR`、`0x04 GET_CHANNELS`。
   - 上电时若单槽位存在有效记录，固件即自动加载 `directions`、`speeds` 与 `PASS_MASKS` 并全部置为 **`Paused`（`is_active = 0`）**，引脚保持高阻弱下拉，等待上位机显式 `run`；不想上电恢复配置时执行 `pico429 profile clear` 清空即可。

### 4. 上位机 CLI、TOML 与 MCP 对齐 (`crates/pico429`)

1. **统一通道类型与校验**：
   - 新增 `ChannelId(u8)` 解析器：仅接受 `ch0`–`ch11`（大小写不敏感），对 `0`–`11` 纯数字直接拒绝并提示必须使用 `CH0`–`CH11`。
   - 应用于全部 CLI 命令、状态表输出（`CH0`–`CH11`）、TOML 解析以及 MCP 工具参数/返回值。
2. **扁平化顶层动词**：
   - `pico429 status [tx|rx|CHx...]`：展示所选通道的状态（`Disabled`/`Paused`/`Active`）、方向、速率及过滤标记（`ALL`/`MASKED`）；移除单次 CLI 固定为 0 的主机缓冲计数列。
   - `pico429 run [tx|rx|CHx...]` / `pico429 stop [tx|rx|CHx...]` / `pico429 reset [tx|rx|CHx...]`：解析角色或通道列表生成 12-bit 掩码下发 `CTRL_CHANNELS`（不允许在同一命令中混用角色词与 `CHx`；全局/按角色无匹配通道时打印提示并正常退出，显式指定 `Disabled` 通道执行 `run` 时直接报错）。
   - `pico429 set <CHx...> <tx|rx|disabled> [high|low] [--run]`：从尾部解析可选 `[high|low]`（省略默认 `high`）与方向关键字，解决 `clap` 变长位置参数吞并方向参数的歧义；默认进入 `Paused`（若此前为 `Active` 需先写配置回 `Paused`），传入 `--run` 且方向非 `disabled` 时一步激活目标通道。
   - `pico429 profile apply <path> [--save] [--run]`、`save`、`load [--run]`、`clear`、`status`（`apply` 严格按先进入 `Paused` -> 可选 `save` -> 可选 `run` 顺序执行）。
   - `send`、`stream`、`listen`、`bit`、`bootsel`、`mcp serve`：保留 `-c/--channel <CHx>` 传参；`send`/`stream` 前校验目标通道必须处于 `Active` + `TX`，否则直接报错；`bit`（默认 `--tx CH0 --rx CH1`）在 `--auto-config` 时设置方向/速率、重置 `rx` 通道 `pass_mask` 并显式仅对测试通道对下发 `run`。
3. **TOML 解析器收紧 (`profile.rs`)**：
   - 键名强制为 `CH0`–`CH11`（大小写不敏感）；校验去重（拒绝同时出现 `[channel.CH0]` 与 `[channel.ch0]`）。
   - 未写出的通道默认 `DISABLED` + 全放行掩码。
   - 对 `TX`/`DISABLED` 通道声明 `filter_mode`/`labels`、或在 `filter_mode = "none"` 时声明非空 `labels` 直接报错；在上位机侧将 `whitelist`/`blacklist`/`none` 编译为 `[u32; 8]` `pass_mask` 后经 `0x10..=0x13` 或 `0x03` 下发。
4. **MCP 工具同步 (`crates/pico429/src/mcp/server.rs`)**：
   - 所有工具参数与返回的通道字段统一改为 `"CH0"`–`"CH11"` 字符串。
   - `pico429_get_status` 返回每通道 `state`（`"active"` / `"paused"` / `"disabled"`）、`direction`、`speed`、`filter`（`"all"` / `"masked"`）及内存统计。
   - 将 `pico429_set_operating_mode` 替换为 `pico429_run_channels`、`pico429_stop_channels`、`pico429_reset_channels`（支持 `"all"` / `"tx"` / `"rx"` 或 `["CH0", ...]` 列表）；`pico429_configure_channels` 默认配置进 `Paused` 状态并支持可选 `run: bool`。

--------------------------------------------------------------------------------

## Alternatives Considered

### Alternative A: 彻底移除 Flash 存储（0 槽位）或保留多槽位（4 槽位）

*   **Pros**：0 槽位可完全删除 `flash_storage.rs`（323 行）与 `PROFILE_OP` 协议；4 槽位可同时在芯片内缓存多个独立场景方案。
*   **Cons**：0 槽位失去单方案掉电记忆能力；4 槽位引入槽位号、32 字节名称分片读写（`SET_NAME_CHUNK`/`GET_NAME_CHUNK`）及 `LIST`/`BOOT` 冗余交互。
*   **Reason for Rejection**：Rejected by author: 保留单槽位 Flash 持久化作为折中，既消除多槽位与名称管理复杂度，又保留单配置保存与上电加载至 `Paused` 的能力。

### Alternative B: 保留 CLI / `listen` 过滤参数或把硬件过滤完全移至上位机

*   **Pros**：CLI 可临时增删单个 Label；上位机过滤无需下发固件位图。
*   **Cons**：12 路 100 kbps 总线同时满载可产生 533.3 KB/s（33,333 帧/秒）流量，纯上位机过滤会冲击 USB 1.1 Full Speed 带宽与固件 4,096 帧缓冲；CLI 保留过滤又会重现覆盖 vs 增量规则的状态歧义与参数膨胀。
*   **Reason for Rejection**：Rejected by author: 固件保留 O(1) 位图过滤以保护 USB 带宽，过滤规则统一收拢进全板 TOML 声明式配置。

### Alternative C: `stop` 时等待发送队列排空后再停用 PIO

*   **Pros**：已提交进发送队列的数据字不会在 `stop` 时丢失。
*   **Cons**：在 12.5 kbps 低速满队列（128 软件队列 + 8 硬件 FIFO = 136 字）下，等待发完最坏阻塞约 392 ms，破坏 `stop` 立即静默总线的确定性，且需引入 `Draining` 状态机并与上位机流式发送产生竞态。
*   **Reason for Rejection**：Rejected by author: `stop` 直接复用 `PurgeTx` 立即清队退回 `Paused`，兼顾微秒级响应与简洁实现。

### Alternative D: `set`、`send`、`stream` 与上电加载自动激活硬件

*   **Pros**：少敲一次 `run` 命令即可直接发流或上电运行。
*   **Cons**：打破“配置与驱动物理总线分离”的安全边界，接线未就绪或上电瞬间可能向外部总线发出非预期脉冲，且导致 CLI 与 MCP 在隐式激活行为上不一致。
*   **Reason for Rejection**：Rejected by author: 明确要求“配置归配置、启动归启动”；`set`、`profile apply`/`load` 与上电加载默认均进入 `Paused`，所有配置命令统一提供显式 `--run` 选项按需一步激活。

### Alternative E: 新增 `frame_type = 0x07` 上传 `pass_mask` 分片（替代 `0x10..=0x13` 操作码段）

*   **Pros**：只占用一个操作码概念，分片序号放在 `flags` 字节。
*   **Cons**：需要在 `usb_service.rs` 接收解析主循环、控制队列路由和校验逻辑中新增一条 `frame_type` 分支，而 `0x10..=0x13` 直接复用现有 `CMD_REQ` / `USB_CMD_REQ_QUEUE` / `CMD_ACK` 机制。
*   **Reason for Rejection**：选用连续操作码段 `0x10..=0x13` 复用现有命令同步应答通道，改动面更小且帧头路由逻辑不变。

### Alternative F: 保留纯数字 `0..11`、旧版 `[channel.0]` TOML 与 `0x4239` Flash 兼容层

*   **Pros**：已有外部脚本与旧 TOML 无需修改即可运行。
*   **Cons**：在协议、CLI 解析、Flash 解码与文档中长期维护两套格式，且旧版 `0x4239` 全零位图若不作废会导致升级后误丢弃全部接收帧。
*   **Reason for Rejection**：Rejected by author: 彻底放弃历史兼容，直接统一为 `CH0`–`CH11` 并升级 `PROFILE_MAGIC = 0x423A` 安全清空旧 Flash 记录。

--------------------------------------------------------------------------------

## Non-Functional Requirements

*   **安全与实时性**：Flash 擦写期间关闭全局中断约 40–100 ms，因此所有会修改 Flash 的 `PROFILE_OP` 指令必须通过 `HARDWARE_RUNNING_MASK == 0` 硬性互锁，禁止在任意通道处于 `Active` 时擦写 Flash。
*   **热路径性能**：RX 过滤路径使用单份无锁 `[AtomicU32; 8]` 原子字读取（O(1) 位与判断），避免在 12 路高频中断唤醒路径中加锁互斥。
*   **切面干净度**：升级后 `PROFILE_MAGIC` 从 `0x4239` 变更为 `0x423A`，上电自动将旧版 Flash 内容判定为空槽；旧版 `profiles/*.toml` 同步替换为 `[channel.CHx]` 格式。

--------------------------------------------------------------------------------

## Detailed Implementation Plan

### Target Files to Create/Modify

以下 15 项（共涉及 21 个既有文件）均为对既有文件的就地变更（不引入额外兼容层）：

1. **`[Modify]` `crates/arinc429-core/src/filter.rs`**
   * **变更动机**：移除三态 `FilterMode`（AcceptAll / Whitelist / Blacklist）与 `FilterError::ModeMismatch`，在公共核心库内为宿主端编译、Flash 持久化与固件热路径提供统一的 256-bit `pass_mask`（`1 = pass, 0 = drop`）位图模型。
   * **结构与接口设计**：
     * 删除 `FilterMode` 枚举、`FilterError`（含 `ModeMismatch`）及 `mode` 字段；保留 `LabelFilter { bitmap: [u32; 8] }`（即 256-bit `pass_mask`，`Default::default()` 与 `pass_all()` 均返回全 `1` 位图 `[0xFFFF_FFFF; 8]`）。
     * 提供 `pass_all()`、`drop_all()`、`from_allow_labels(&[Label])`、`from_block_labels(&[Label])`、`from_bitmap([u32; 8])`、`bitmap() -> [u32; 8]`、`is_pass_all() -> bool`、`pass_count() -> u32` 与 O(1) 位图按位与匹配 `matches(label: Label) -> bool`（由原 2 参收窄为 1 参）。
     * 更新本文件内联单元测试，验证全放行、全拦截、白名单编译、黑名单编译与非对称边界 Label（`0o000`、`0o203`、`0o310`、`0o377`），并补充结合 `ArincWord(raw).label()` 解析非回文物理总线原始字（如 `0x13` -> `0o310`）经过 `LabelFilter::matches` 的回归断言。

2. **`[Modify]` `crates/arinc429-core/src/protocol.rs` 与 `[Modify]` `crates/arinc429-core/src/lib.rs`**
   * **变更动机**：用单通道控制指令 `CTRL_CHANNELS` 与 4 帧分块掩码操作码 `SET_PASS_MASK_0..=3` 取代全局 `SET_OPERATING_MODE`；将 Flash 持久化记录 `ProfileRecord` 升级为单槽无名称无独立自启开关格式，并通过 `PROFILE_MAGIC` 升级使旧格式在校验时失效。
   * **结构与接口设计**：
     * **操作码与常量 (`opcodes`)**：
       * 新增常量 `pub const ALL_CHANNELS_ID: u8 = 0x0F;`（匹配 `BinaryFrame` 4-bit `channel` 线格式 `0..=15`，`CH0..=CH11` 占用 `0..=11`）；移除旧 `FilterAction` 动作枚举（原仅用于旧 `SET_FILTER`）。
       * 将 `0x05` 由 `SET_OPERATING_MODE` 重定义为 `CTRL_CHANNELS`：`payload_0[0..=11]` 为目标通道掩码（`bit 0..=11` 对应 `CH0..=CH11`），`payload_1` 为动作码（`0 = Stop/Pause`，`1 = Run/Active`，`2 = Reset` 至 `Disabled + 100k + pass_mask 全 1` 且 `is_active = 0`）。若 `payload_0 == 0`、`payload_0 & !0x0FFF != 0` 或 `payload_1 > 2`，固件返回 `ERR_INVALID_PARAM`。
       * 通道配置（保持原操作码不变：`SET_CHANNEL_CFG = 0x02`, `CFGBATCH = 0x07`；禁止占用已被 `opcode` 使用的 `flags` 字节）：`SET_CHANNEL_CFG` 通过 `payload_1` bit 0 携带 `auto_run: bool`（`0 = 写入配置并进入 Paused`，`1 = 当 direction != Disabled 时写入配置并激活为 Active`）；`CFGBATCH` 直接复用 `payload_0`（`CH0..=CH7`）与 `payload_1[0..=15]`（`CH8..=CH11`）中每个 4-bit nibble 的 `bit 3`（`is_active`）表达该通道 `auto_run`（`enable == 0` 时强置 `0`）。
       * 过滤掩码分块写入与重置：新增 `SET_PASS_MASK_0..=SET_PASS_MASK_3 (0x10..=0x13)`（`chunk_idx = opcode & 0x03`），每帧在 `channel` 指定 `0..=11`、在 `payload_0`/`payload_1` 携带 2 个连续的 `u32` 掩码字，共 4 帧（64B）完整覆盖 `pass_mask[0..=7]`；原 `0x03` 改作 `RESET_PASS_MASK`，单帧在 `channel == 0..=11` 时将单通道、在 `channel == ALL_CHANNELS_ID (0x0F)` 时将全部 12 路重置为 `[0xFFFF_FFFF; 8]`（`12..=14` 返回 `ERR_INVALID_PARAM`）。
       * 单槽管理（`PROFILE_OP = 0x09`，所有请求忽略 `req.channel` 并由 `sub_op = (req.payload_0 & 0xFF) as u8` 分派）：移除 `LIST`、`BOOT`、`CLEAR_BOOT`、`CLEAR_ALL`、`SET_NAME_CHUNK`、`GET_NAME_CHUNK`；定义以下 5 个子动作（控制位统一在 bit 8 以上传递，不覆盖最低字节 `sub_op`）：
         * `0x00 STATUS`：无附加载荷；ACK `payload_0 = (has_valid as u32) | ((crc16 as u32) << 16)`，`payload_1 = 0`。
         * `0x01 SAVE`：将当前 RAM 配置与 `PASS_MASKS` 写入单槽；成功回 `OK` 并在 `payload_0` 携带新 `crc16`，失败回 `ERR_FLASH`。
         * `0x02 LOAD`：`auto_run = ((req.payload_0 >> 8) & 1) != 0`；空槽返回 `ERR_FLASH`；有效时加载进 `Paused`，若 `auto_run == true` 且存在非 `Disabled` 通道（`non_disabled_mask != 0`）再将其激活为 `Active`（若全 12 路均为 `Disabled` 则跳过激活直接回 `OK`）。
         * `0x03 CLEAR`：清空单槽并写入新代次空 `META_PAGE`（空槽幂等回 `OK`）。
         * `0x04 GET_CHANNELS`：读取单槽记录（空槽返回 `ERR_FLASH`），ACK 返回与 `QUERY_STATUS` 相同布局的 12 路 4-bit nibble（`is_active` 置 `0`）及 `payload_1[16..=27]` 的 `filter_non_default_mask`，供 `pico429 profile status` 展示持久化通道摘要。
       * 4-bit Nibble 与 `QUERY_STATUS (0x08)`：将 `pack_channel_nibble`、`unpack_channel_nibble`、`pack_12_channels`、`unpack_12_channels` 签名统一更新为 4 元组 `(enable: bool, is_rx: bool, high_speed: bool, is_active: bool)`，将 `bit 3` 复用为 `is_active`（`enable == 0` 时强置 `0`）；`QUERY_STATUS` 回包 `payload_0` 携带 `CH0..=CH7` nibble，`payload_1[0..=15]` 携带 `CH8..=CH11` nibble，`payload_1[16..=27]` 携带 12-bit `filter_non_default_mask`，`ack.channel` 置 `0`。
     * **持久化记录 (`ProfileRecord`)**：
       * `PROFILE_MAGIC` 从 `0x4239` 升级为 `0x423A`。
       * 删除 `slot: u8`、`name: [u8; 32]`、`filter_modes: [u8; 12]` 与 `get_channel_filter()`；定义精确 512 字节小端偏移：`magic: [0..2]`、`is_valid: [2]`、`reserved_0: [3]`（保留填 `0`）、`directions: [4..16]`、`speeds: [16..28]`、`filter_bitmaps: [28..412]`（12 × `[u32; 8]` = 384B，4 字节对齐，即 256-bit `pass_mask`）、`reserved_1: [412..510]`、`crc16: [510..512]`。
       * `ProfileRecord::default()` 必须将 `filter_bitmaps` 初始化为全放行 `[[0xFFFF_FFFF; 8]; 12]`；`verify()` 增加 `is_valid == 1`、`directions[i] <= 2`、`speeds[i] <= 1` 校验；同步更新 `test_nibble_packing_roundtrip` 与 `test_profile_record_roundtrip`（改用 `LabelFilter::from_bitmap(rec.filter_bitmaps[ch]).matches(label)`）。
     * **`lib.rs`**：移除 `FilterMode`、`FilterError`、`FilterAction` 导出，补充导出 `ALL_CHANNELS_ID` 等新增协议常量。

3. **`[Modify]` `crates/arinc429-core/tests/stream_protocol_tests.rs`**
   * **变更动机**：扩展主机端集成测试覆盖新增控制与过滤掩码协议帧的编解码回归。
   * **变更内容**：保留既有流式发送/信用/CRC 断言，并新增 `CTRL_CHANNELS`、`SET_PASS_MASK_0..=3`、`RESET_PASS_MASK (ALL_CHANNELS_ID = 0x0F)`、`QUERY_STATUS` 4-bit `is_active` 编码及新版 `ProfileRecord (0x423A)` 序列化/魔数校验失败测试。

4. **`[Modify]` `crates/firmware/src/channel.rs`**
   * **变更动机**：废除全局 `OperatingMode` 门控与双份通道过滤器副本，建立单通道三态运行时模型、完成屏障及锁无关单份 `PASS_MASKS`。
   * **结构与接口设计**：
     * 删除 `OperatingMode`、`GLOBAL_OPERATING_MODE`、`operating_mode()`、`set_operating_mode()`、`is_config_mode()`、`pause_all_channels()`、`resume_all_channels()` 及互斥表 `RUNTIME_CHANNEL_FILTERS`、`update_channel_filter()`、`set_channel_filter_direct()`、`get_channel_filters_snapshot()`。
     * 删除 `ChannelError::ChannelDisabled(u8)` 并将 `ChannelError::ConfigMode(u8)` 替换为 `ChannelError::NotActive(u8)`；重写 `send_to_channel_tx` 与 `apply_channel_config` / `apply_all_channels_batch`：发包不再检查全局运行态，仅校验目标通道处于 `is_active && is_tx`（否则分别返回 `NotActive` 或 `NotTxChannel`，且 `NotActive` / `NotTxChannel` 拒绝分支不再累加 `DROPPED_TX_WORDS` 或置位 `CREDIT_DIRTY_MASK`，仅队列满 `QueueFull` 计入丢弃）；同时移除 `apply_channel_config` / `apply_all_channels_batch` / `apply_profile` 入队前的前置 `set_channel_config` 调用（改由 `ChannelDevice` 完成硬件后统一写入，保证状态可见性严格一致）；配置函数支持传入 `auto_run: bool`。
     * 在 `RUNTIME_CHANNEL_CONFIG` nibble 中使用 `bit 3` 表达 `is_active`（与 `enable` 组合构成 `Disabled` / `Paused` / `Active` 三态），新增 `HARDWARE_RUNNING_MASK: AtomicU16`（仅在 PIO 实际处于使能运行态时置位对应 bit，供 `usb_service` 做 Flash 写入互锁）。
     * 将现有 `PURGE_DONE_SIGNALS` 通用化为控制与排空完成屏障（保留 `(u32, u32)` 回传 `(drained, total_handled)` 供 `ABORT_TX`/`Stop`/`Reset` 复用，并用于 `Configure`/`Run` 状态切换同步）。规定所有多通道派发函数（`apply_all_channels_batch`、`apply_profile`、`dispatch_ctrl_channels`）统一先对全部目标通道信号执行 `reset()` 并批量入队，再共享总计 `200 ms` 截止时间等待所有目标通道就绪（避免 12 路串行等待导致最坏 `2.4 s` 超出上位机 `500 ms` 命令超时）。
     * 新增单份锁无关滤波表 `PASS_MASKS: [[AtomicU32; 8]; 12]`（上电常量初始化为 `0xFFFF_FFFF`）及写入函数 `commit_pass_mask(ch, &[u32; 8])`、`reset_pass_mask(ch)`、`filter_non_default_mask() -> u16`。
     * 扩展 `ChannelControlCmd`：`Configure { direction, speed, auto_run }`、`Run`、`Stop`、`Reset`、`PurgeTx`；新增 `dispatch_ctrl_channels(mask: u16, action)` 并返回统一完成结果。
     * 调整 `apply_profile(rec: &ProfileRecord)`：将 `filter_bitmaps`（`pass_mask`）写入 `PASS_MASKS` 并向各通道下发 `Configure { auto_run: false }`（共享 `200 ms` 截止时间等待全部通道就绪），不使能 PIO 状态机输出，引脚保持高阻弱下拉。

5. **`[Modify]` `crates/firmware/src/driver/device.rs`**
   * **变更动机**：剔除任务本地冗余 `filter` 副本，让每路 `ChannelDevice` 自主维护三态运行门控、完成信号与 `Stop` 立即丢弃队列排空。
   * **结构与接口设计**：
     * 为 `ChannelDevice` 新增 `channel_id: u8` 与 `active: bool` 成员，修改 `ChannelDevice::new(channel_id, ...)` 签名并删除 `filter: LabelFilter` 参数及 `SetFilter` 内部消息分支；每次更新硬件与队列后写入 `RUNTIME_CHANNEL_CONFIG[ch]`、`HARDWARE_RUNNING_MASK` 并触发对应通道完成信号。
     * **统一停机清队助手与幂等迁移规则**：
       * 抽取停机静默助手 `halt_and_purge(ch, &mut sm)`：关闭 PIO SM、将 TX 引脚重新设为 `Pull::Down` + `Direction::In`（确保物理高阻弱下拉）、清空 PIO TX FIFO 与 `CHANNEL_TX_QUEUES[ch]`、递增 `DROPPED_TX_WORDS[ch]`、置位 `CREDIT_DIRTY_MASK` 与 `CREDIT_SIGNAL`，并清零 `HARDWARE_RUNNING_MASK` 对应 bit。
       * `Configure(dir, speed, auto_run)`：调用 `halt_and_purge`；只要 `dir != Rx` 均调用 `reset_pass_mask(ch)` 防止切换方向后残留 `MASKED` 标记；若 `dir == Disabled`，置 `active = false`；否则更新方向/速率，仅当 `auto_run == true` 时使能 PIO SM、置 `active = true` 与 `HARDWARE_RUNNING_MASK` 对应 bit，否则进入 `Paused`。更新 `RUNTIME_CHANNEL_CONFIG[ch]` 后触发完成信号。
       * `Run`：若当前已为 `Active` 则保持幂等（不调用 `sm.restart()` 打断发送）并直接触发完成信号；若为 `Paused`（`dir != Disabled`），使能 PIO SM、置 `active = true`、`HARDWARE_RUNNING_MASK` 与 `RUNTIME_CHANNEL_CONFIG[ch]` 后触发完成信号；若为 `Disabled`，保持 `Disabled` 并触发完成信号。
       * `Stop`：若已处于 `Paused` 或 `Disabled` 则幂等触发完成信号；若为 `Active`，执行 `halt_and_purge` 后进入 `Paused`（保留方向/速率/`PASS_MASKS`），更新 `RUNTIME_CHANNEL_CONFIG[ch]` 并触发完成信号。
       * `Reset`：执行 `halt_and_purge`，清空方向为 `Disabled`、速率恢复默认 `100k` 并调用 `reset_pass_mask(ch)`，更新 `RUNTIME_CHANNEL_CONFIG[ch]` 为 `Disabled` 后触发完成信号。
     * **RX 热路径与位翻转修正**：仅在 `active && dir == Rx` 时采样；收到 32-bit ARINC 字后提取总线低字节执行位翻转 `let label = ((word & 0xFF) as u8).reverse_bits() as usize;`（匹配 `Label::to_octal()` 位序），执行 `(PASS_MASKS[ch][label >> 5].load(Relaxed) & (1u32 << (label & 31))) != 0`，O(1) 命中则写入 USB 上行队列。

6. **`[Modify]` `crates/firmware/src/flash_storage.rs`**
   * **变更动机**：从 4 槽位+命名+自启标志收敛为单槽位配置记录存储，保留双扇区 Ping-Pong 原子提交以保障掉电安全。
   * **结构与接口设计**：
     * 删除 `MAX_PROFILE_SLOTS`、多槽字节偏移遍历、`slot`/`name` 读写、`boot_slot` / `set_boot_slot` / `clear_boot_slot` 以及 `check_legacy_sector_b()` 历史升级兼容逻辑。
     * 单槽扇区布局：`SECTOR_STORAGE_LEN` 收敛为 `768` 字节（`[0..512]` 为 1 份 `ProfileRecord`，`META_OFFSET = 512` 起的 `256B` 为元数据页：`[0..4] SECTOR_MAGIC`、`[4..8] generation`、`[254..256] meta_crc16`）。
     * 提供精确方法签名：`load_profile(&self) -> Option<ProfileRecord>`、`save_profile(&mut self, rec: &mut ProfileRecord) -> Result<u16, FlashError>`（内部置位 `is_valid = 1`、重算并返回新 `crc16`）、`clear_profile(&mut self) -> Result<(), FlashError>`（记录区清零并写入递增 `generation` 的有效 `META_PAGE`，防止旧扇区复活）、`status(&self) -> (bool /* has_valid */, u16 /* crc16 */)`。
     * 因 `PROFILE_MAGIC` 变更至 `0x423A`，旧版 `0x4239` 扇区记录在 `verify()` 校验失败后被判定为空槽。

7. **`[Modify]` `crates/firmware/src/usb_service.rs`**
   * **变更动机**：实现单通道控制、`pass_mask` 4 帧分块提交、单槽 Flash 派发、TX 运行态门禁以及 Flash 擦写期间的物理运行互锁。
   * **结构与接口设计**：
     * **移除**：`SET_OPERATING_MODE` 分支、旧 `SET_FILTER (0x03)` 增量分支、`STAGED_PROFILE_NAME` 静态缓冲及 `is_config_mode()` 限制；`SET_CHANNEL_CFG (0x02)` 与 `CFGBATCH (0x07)` 改为随时可用，解析载荷中的 `auto_run` 位并等待 `channel.rs` 完成屏障（共享 `200 ms` 截止时间，超时返回 `ack_status::ERR_MODE_CONFLICT`）后回复 `CMD_ACK`。
     * **TX 门禁**：
       * `TX_RAW_WORD`：非 `Active` 或非 `Tx` 时回复失败 `CMD_ACK`（`Paused`/`Disabled` 返 `ERR_MODE_CONFLICT`，`Rx` 通道返 `ERR_INVALID_PARAM`）。
       * `STREAM_TX_DATA`：在 `usb_cdc_rx_task` 匹配 `Err(ChannelError::NotActive(ch))` 或 `Err(ChannelError::NotTxChannel(ch))` 时，立即向 `USB_CMD_RESP_QUEUE` 发送 `frame_types::ASYNC_EVENT`（`flags` 置 `ERR_MODE_CONFLICT` / `ERR_INVALID_PARAM`，不改动 `DROPPED_TX_WORDS`/`CREDIT_DIRTY_MASK`），拒绝入队。
     * **新增与更新指令分发**：
       * `CTRL_CHANNELS (0x05)`：校验掩码合法性（`0` 或高位非零或动作码 `> 2` 回 `ERR_INVALID_PARAM`）；执行 `Run` 时若目标掩码含 `Disabled` 通道回 `ERR_MODE_CONFLICT`；合法则调用 `dispatch_ctrl_channels`（共享 `200 ms` 完成屏障，超时回 `ERR_MODE_CONFLICT`）后回复 `CMD_ACK`。
       * `SET_PASS_MASK_0..=3 (0x10..=0x13)`：按 `(staged_ch, chunk_mask, [u32; 8])` 暂存分片（切通道或收到 `chunk 0` 时重置暂存），当 `chunk_mask == 0b1111` 时批量写入 `PASS_MASKS[ch]`；`RESET_PASS_MASK (0x03)` 在 `channel = 0..=11` 重置单路、`channel = ALL_CHANNELS_ID (0x0F)` 重置全 12 路、`12..=14` 回 `ERR_INVALID_PARAM`。
       * `QUERY_STATUS (0x08)`：回包携带 12 路含 `is_active` 的 nibble 与 `filter_non_default_mask`（`payload_1[16..=27]`），`ack.channel = 0`。
     * **Flash XIP 互锁**：所有执行 Flash 擦写的操作（`PROFILE_OP` 的 `SAVE` / `CLEAR`）入口处检查 `HARDWARE_RUNNING_MASK.load(Acquire) == 0`；若不为 `0` 则直接回复失败 `CMD_ACK`（`ERR_MODE_CONFLICT`），不进入关中断擦写流程。
     * **`PROFILE_OP (0x09)` 子命令**：按 Item #2 定义的精确请求/ACK 位格式实现 `0x00 STATUS`、`0x01 SAVE`、`0x02 LOAD`（调用 `apply_profile` 置 `Paused` 后按 `auto_run` 位决定是否激活 `non_disabled_mask != 0` 通道）、`0x03 CLEAR`、`0x04 GET_CHANNELS`。

8. **`[Modify]` `crates/firmware/src/main.rs`**
   * **变更动机**：适配新版 `ChannelDevice::new()` 签名，并将上电加载简化为只要单槽有效即自动载入 `Paused` 状态。
   * **变更内容**：更新 12 路 `ChannelDevice::new(ch, ...)` 初始化调用（去掉 `LabelFilter::new_accept_all()`）；启动时调用单槽 `mgr.load_profile()`，只要返回 `Some(rec)` 即调用 `apply_profile(&rec)` 恢复 12 路配置与 `PASS_MASKS` 并等待各通道进入 `Paused`（无有效记录则全部保持 `Disabled`）。

9. **`[Modify]` `crates/pico429/src/profile.rs`**
   * **变更动机**：将 TOML 配置文件格式重构为全板 12 通道声明模型，强制使用 `[channel.CH0]`–`[channel.CH11]` 键名并在宿主机侧完成 `filter_mode`/`labels` 到 `pass_mask` 的校验与编译。
   * **Schema 与解析逻辑设计**：
     * **精确结构体 Schema**：`TomlProfileRoot` 启用 `#[serde(deny_unknown_fields)]`，仅允许 `description: Option<String>` 与 `channel: HashMap<String, ChannelConfigEntry>`（移除旧 `GlobalMeta` 与 `ProfileMeta` 含 `boot_slot`/`name`/`version`）；`ParsedProfile` 移除 `name` 与 `boot_slot`，保留 `description: Option<String>` 与 `channels: [ParsedChannelConfig; 12]`（含 `direction`、`speed`、`pass_mask: [u32; 8]`、`is_masked: bool`）。
     * **通道键解析函数 `parse_channel_id(s: &str) -> Result<u8>`**：严格大小写不敏感精确匹配 `"CH0"`–`"CH11"` 这 12 个枚举字符串（拒绝 `"CH01"`/`"ch00"`/空白/符号及纯数字 `"0"`–`"11"`），并校验大小写折算后不得重复声明同一通道。该函数复用于 CLI 与 MCP 校验。
     * **全板补全与过滤编译**：未写入 TOML 的通道自动补全为 `Disabled` + 全放行 `pass_mask`（`[0xFFFF_FFFF; 8]`）；允许不含任何 `[channel.*]` 节的空 TOML。`labels` 支持 `"0o"`/`"0O"` 前缀及纯 `1–3` 位八进制数字（`000..=377`），拒绝 `"0x"` 与负数；禁止 `TX`/`Disabled` 通道声明非 `"none"` 的 `filter_mode` 或非空 `labels`，禁止 `filter_mode = "none"` 搭配非空 `labels`；允许 `whitelist + labels = []`（编译为全丢弃）与 `blacklist + labels = []`（编译为全放行）；在宿主机调用 `LabelFilter` 编译为 `[u32; 8]` `pass_mask`。

10. **`[Modify]` `crates/pico429/src/transport/device.rs`**
    * **变更动机**：适配新版下位机协议并向 CLI 与 MCP 提供统一的高层控制、`pass_mask` 4 帧下发、流控重同步与上下文错误处理 API。
    * **接口设计**：
      * 状态结构 `DeviceStatus`：`query_status()` 返回的 `DeviceStatus` 仅含每通道 `state: ChannelState (Disabled | Paused | Active)`、`direction`、`speed`、`is_masked: bool`（解析 `filter_non_default_mask`）4 项设备状态（接收统计由长驻 MCP `pico429_get_status` 从 `DeviceManager::ring_buffers().stats(ch)` 读取）；移除 `query_status()` 原返回的全局 `mode: u8` 字节。
      * 删除 `configure_filter()`、`apply_profile_batch()` 及所有多槽 `slot`/`name`/`boot` 参数与方法。
      * 新增与更新方法：`ctrl_channels(mask: u16, action)`（封装 `run_channels` / `stop_channels` / `reset_channels`）、`configure_channel(..., run: bool)`（调用 `SET_CHANNEL_CFG`）、`upload_pass_mask(ch, mask: &[u32; 8])`（发 `0x10..=0x13` 4 帧）、`reset_pass_mask(ch_or_all)`（发 `RESET_PASS_MASK` 含 `ALL_CHANNELS_ID = 0x0F`）、`apply_profile_toml(profile: &ParsedProfile, run: bool)`（先停机、逐路配置、`0x10..=0x13`/`0x03` 下发掩码，若 `run == true` 再仅对非 `Disabled` 通道激活）。
      * **流控信用与异常处理闭合**：`ctrl_channels(Stop/Reset)`、切 `Paused` 的 `configure_channel`、`apply_profile_toml` 与 `profile_load` 均在向固件发命令**前**先调用 `scheduler.abort_channel(ch)` 并清理 `write_queues.stream_queue` 中对应通道（或全部 12 路）滞留帧，收到 ACK 后再调用 `sync_channel_credits(ch)` / `sync_all_credits()`（同步根据最新通道速率重置流控上限 `128` / `32`）；`stream_words_with_progress` 开流前前置调用 `query_status()` 校验通道为 `Active + TX`（否则立即报错），同时 `reader_thread` 收到异常 `ASYNC_EVENT`（`ERR_MODE_CONFLICT`/`ERR_INVALID_PARAM`）时触发 `scheduler.abort_channel(ch)` 立刻打断在途发送。
      * 单槽 Flash 方法：`profile_status()`（调用 `0x00 STATUS`，仅当 `has_valid == true` 时再调用 `0x04 GET_CHANNELS`）、`profile_save()`、`profile_load(run: bool)`、`profile_clear()`。
      * 上下文错误映射：底层 `send_command` 返回原始 `ack_status` 错误，由 `profile_*`、`ctrl_channels`、`send_word` / `stream_words` 各自将 `ERR_MODE_CONFLICT` 映射为精确中文提示（例如 Flash 操作提示“存在 `Active` 通道，请先执行 `pico429 stop`”，发包操作提示“通道处于 `Paused`/`Disabled`，请先执行 `pico429 run <CHx>`”）。

11. **`[Modify]` `crates/pico429/src/main.rs`**
    * **变更动机**：将嵌套 `Config` 子命令重构为顶层扁平动词 CLI，统一 `CH0`–`CH11` 通道语法。
    * **CLI 语法与执行伪代码**：
      * **目标选择器 (`TargetSelector`)** 解析规则：
        * 无参 -> `All`（全部 12 路）。
        * 单个角色词 `"tx"` 或 `"rx"`（大小写不敏感） -> `Role(Tx | Rx)`。
        * 一个或多个 `CH0`–`CH11`（复用 `parse_channel_id`） -> `Explicit(mask)`（重复 `CH0 ch0` 按位或去重）。
        * 同时出现多角色词（如 `tx rx`）、角色词与 `CHx` 混用、或纯数字 `0..=11` 时直接报错返回 `Err`。
      * **扁平顶层动词**：
        * `pico429 status [tx|rx|CHx...]`：表头移除原 `Operating Mode :`，改为三态统计汇总（`Active / Paused / Disabled`）；表格以 `CH0`–`CH11` 展示状态、方向、速率及过滤标记（`ALL` / `MASKED`）；移除单次 CLI 固定为 0 的主机缓冲计数列。
        * `pico429 run [tx|rx|CHx...]`：无参或按角色时均先调用 `query_status()` 筛选匹配且非 `Disabled` 的通道生成掩码下发 `ctrl_channels(Run)`；显式指定某 `Disabled` 通道（如 `run CH0`）直接报错 `Err`；无参或按角色时待操作集合为空则打印中文状态提示并正常退出（`Ok(())`）。
        * `pico429 stop [tx|rx|CHx...]` / `pico429 reset [tx|rx|CHx...]`：先按目标集合过滤，若角色/全局为空则打印提示并正常退出（`Ok(())`）；否则调用 `ctrl_channels(Stop/Reset)`。
        * `pico429 set <CHx...> <tx|rx|disabled> [high|low] [--run]`：从尾部解析可选 `[high|low]`（保留 `"high"`/`"100k"`/`"100"` 与 `"low"`/`"12.5k"`/`"12k5"`/`"12"` 别名，省略默认 `high`）与方向关键字；禁止 `disabled` 与 `--run` 或速率参数组合（遇到即报错）；仅针对目标通道循环调用 `SET_CHANNEL_CFG (0x02)`（不调用全 12 路 `CFGBATCH`）。
        * `pico429 profile <status|apply <file.toml> [--save] [--run]|save|load [--run]|clear>`：单槽操作（无 `boot` / `--boot`）；`apply` 严格按先 `apply_profile_toml(&parsed, false)` 进入 `Paused` -> 可选 `profile_save()` -> 最后 `--run` 激活非 `Disabled` 通道顺序执行；`profile status` 当 `0x00 STATUS` 返回 `!has_valid` 时跳过调用 `0x04 GET_CHANNELS` 直接显示空槽状态；Flash 写入遇 `Active` 通道提示先执行 `pico429 stop`。
        * `pico429 send -c <CHx> ...`、`stream -c <CHx> ...`、`listen [-c <CHx>]`、`bit [--tx <CHtx>] [--rx <CHrx>] [--auto-config]`：移除 `Config` 命令子树（确认 `listen` 保持无标签过滤参数），通道参数统一调用 `parse_channel_id` 强制 `CH0`–`CH11`；`bit --auto-config` 配置测试对后重置 `rx` 通道 `pass_mask` 并仅激活该测试对。
      * **内联单元测试**：补充 `#[cfg(test)]` 单元测试覆盖 `TargetSelector`（无参/角色/多通道/去重/冲突报错/纯数字拒绝）、`set` 尾部解析与 `disabled --run` 拒绝以及 `profile apply` 参数组合校验。

12. **`[Modify]` `crates/pico429/src/mcp/server.rs`**
    * **变更动机**：使 MCP 工具的通道参数校验、状态字段与三态控制语义与 CLI/固件保持一致。
    * **Tool 契约调整**：
      * 移除 `pico429_set_operating_mode` 工具。
      * 新增 `pico429_run_channels`、`pico429_stop_channels`、`pico429_reset_channels`，统一入参结构体 `{ scope: Option<String>, channels: Option<Vec<String>> }`（`scope` 接受 `"all"`/`"tx"`/`"rx"`，与 `channels` 互斥；皆省略等价 `scope = "all"`；`channels: Some(vec![])` 空数组直接返回参数错误；`pico429_run_channels` 在 `scope` 无匹配通道时返回提示文本、在 `channels` 显式包含 `Disabled` 通道时返回错误；`stop`/`reset` 同时取消关联通道后台 `StreamJob`）。
      * 更新 `pico429_configure_channels`：移除 `ConfigureChannelsParams.operating_mode` 与隐式切入 Operational 逻辑；在发送任何下位机指令前先对整批 `channels` 完成 `parse_channel_id` 与 `"tx"`/`"rx"`/`"disabled"` 合法性预校验；通道标识严格接受 `"CH0"`–`"CH11"`，新增可选 `run: Option<bool>`（默认 `false` 保持 `Paused`；当 `run == Some(true)` 且批次混含 `Disabled` 时仅激活配置为 `TX`/`RX` 的通道，若全为 `Disabled` 则返回参数错误）。
      * 更新 `pico429_get_status`（移除顶层 `"operating_mode"`，每通道返回 `{ channel: "CH0"–"CH11", state: "active"|"paused"|"disabled", direction: "tx"|"rx"|"disabled", speed: "high"|"low", filter: "all"|"masked", ... }`，以 `"state"` 替代 `"enabled"`，接收统计由 `DeviceManager::ring_buffers().stats(ch)` 读取）与 `pico429_get_latest_labels` / `pico429_fetch_telemetry`（在 `server.rs` 中将 `CvtLabelValue.channel` 与 `TelemetryWord.channel` 映射为 `"CH0"`–`"CH11"` 字符串 DTO）。
      * 更新 `pico429_run_bit`：移除 `set_operating_mode(1)`，校验 `tx_channel != rx_channel` 并先调用 `self.jobs.abort_channel_jobs(tx_ch).await` -> 停止关联在跑通道 -> 配置 `tx_channel`/`rx_channel` -> 重置 `rx_channel` 的 `pass_mask` -> 仅激活测试通道对；并更新其余工具通道入参校验为 `"CH0"`–`"CH11"`。
      * **内联单元测试**：补充 `#[cfg(test)]` 单元测试覆盖通道入参校验、`channels: Some(vec![])` / `scope` 校验、配置批量预校验与 `"CH0"`–`"CH11"` DTO 序列化输出。

13. **`[Modify]` `crates/pico429/tests/streaming_tests.rs`**
    * **变更动机**：使宿主机集成测试覆盖新的 TOML Schema 与通道标识校验规则。
    * **变更内容**：将 `test_profile_accepts_shipped_global_and_rejects_legacy_filter` 重命名为 `test_profile_accepts_shipped_profiles_and_rejects_legacy_fields`，移除旧 `assert!(!parsed.name.is_empty())` 断言；验证新 `profiles/*.toml` 通过、未配置通道补全为 `Disabled`、空 TOML 与空 `whitelist`/`blacklist` 合法、`filter_mode`/`labels` 编译为 256-bit `pass_mask`、以及 `TX` 通道设过滤、重复大小写键、`[channel.0]`、`[global]` 或旧 `filter` 字段均被拒绝。

14. **`[Modify]` `profiles/*.toml`（`avionics_bench.toml`, `bit_loopback.toml`, `default_silent.toml`, `loopback_ch0_ch1.toml`）**
    * **变更动机**：同步切换示例与自检配置模板至新 `[channel.CHx]` 全板声明格式。
    * **变更内容**：删除 `[global]` 与 `[profile]` 废弃节（可按需保留顶层 `description = "..."`），将 `[channel.0]` 等改为 `[channel.CH0]`（未激活通道省略即默认 `Disabled`），保持 `filter_mode` 与 `labels` 演示白名单/黑名单/全放行配置。

15. **`[Modify]` `README.md`、`[Modify]` `docs/USER_GUIDE.md` 与 `[Modify]` `docs/HARDWARE_MANUAL.md`**
    * **变更动机**：确保用户手册与工程说明同步更新为新控制模型与协议规范。
    * **变更内容**：重写 `README.md` 与 `docs/USER_GUIDE.md` 中的快速上手、三态状态机流程、扁平 CLI 示例（`send -c CH0`，移除 `boot` 命令说明）、TOML 过滤说明、将硬编码“10 项 MCP 工具”更新为 **12 项** 并刷新 `USER_GUIDE.md` 第六节二进制协议操作码表；更新 `docs/HARDWARE_MANUAL.md` 中涉及通道启停与状态的命令引用。

### Verification Plan

在实现修改后，按以下顺序分层执行单元测试、工作区构建检查及板级回环与 Flash 流程核验：

1. **宿主机单元测试与核心协议回归**：
   * 运行 `cargo test -p arinc429-core`：验证 `LabelFilter`（`pass_mask` 构建、结合 `ArincWord::label()` 解析非回文总线原始字验证位图匹配、边界 Label 读写、黑白名单编译）、`CTRL_CHANNELS`、`SET_PASS_MASK_0..=3`、`RESET_PASS_MASK (ALL_CHANNELS_ID = 0x0F)` 帧编解码、4-bit `is_active` Nibble 打包及 `ProfileRecord (0x423A)` 512B 序列化与 CRC 校验通过。
   * 运行 `cargo test -p pico429`（涵盖全部单元与集成测试）：验证 `TargetSelector`（多角色词/混用报错、无参/按角色空匹配、重复通道去重）、`set` 尾部解析与 `disabled --run` 拒绝、`profile apply` 参数校验、`parse_channel_id`、`TomlProfileRoot`、`MCP` 参数校验与 `"CH0"`–`"CH11"` DTO 输出以及流控调度测试通过。
2. **工作区静态检查与全目标编译**：
   * 运行 `cargo xtask ci`（涵盖 `cargo-machete` 依赖审计、Host debug `cargo test`、`host build --no-mcp` 与固件 `dev`/`release` 构建）。
   * 显式运行完整宿主端（含 MCP）构建与跨目标静态检查：`cargo xtask host build`、`cargo clippy -p arinc429-core -p pico429 --all-targets` 及 `cargo clippy -p pico-429-firmware --target thumbv8m.main-none-eabihf`。
3. **板级实机联调与故障边界人工核验**（烧录新固件后在真实 RP2350 + CH0/CH1 回环工装上执行）：
   * **上电与旧版 Flash 清理验证**：在预先写入旧版 `0x4239` 记录的开发板上烧录升级后首次上电，确认旧记录校验失败后判定为空槽、全通道处于 `Disabled`。
   * **三态生命周期与 `--run` 验证**：执行 `pico429 set CH0 tx high` 与 `pico429 set CH1 rx high`，验证 `status` 显示均为 `Paused` 且 `send -c CH0 -l 310 -d 0x123` / `stream -c CH0` 报错拒绝；执行 `pico429 run`，验证转为 `Active` 并可通过 `bit` / `send -c CH0` + `listen` 正常收发；执行 `pico429 stop CH0`，验证立即排空发送队列并返回 `Paused`；执行 `pico429 reset CH0`，验证配置清零转为 `Disabled` 且再执行 `pico429 run CH0` 被报错拒绝。
   * **TOML `pass_mask`、MCP 冒烟与单槽断电自载入验证**：使用含白名单/黑名单的 TOML 执行 `pico429 profile apply <file.toml>`（确认默认 `Paused`）与 `--run`（确认一步激活且硬件过滤非回文 Label 生效，`status` 显示 `MASKED`）；在 `Active` 状态下尝试 `profile save` 观测 CLI 输出对应 `ERR_MODE_CONFLICT` 的拒绝提示，确认 XIP 互锁生效；`pico429 stop` 后成功执行 `profile save`（以及测试 `profile apply <file.toml> --save --run` 顺序无冲突），断电重启验证各通道自动加载配置并停留在 `Paused` 状态，再执行 `profile clear` 断电重启确认全通道回到 `Disabled`；通过 `pico429 mcp serve`（stdio JSON-RPC）抽测 `pico429_get_status`、`pico429_configure_channels`、`pico429_run_channels` / `stop` / `reset` 返回的 `"CH0"`–`"CH11"` 字段与三态行为一致。

*Drafted with EGM*
