# Pico-429 0 槽位配置、CLI 精简与固件自主周期发送 (`CyclicTx`) 设计方案

*   **Author:** lihan
*   **Status:** Draft (Revised after Red-Team Audit)
*   **Date:** 2026-11-30

--------------------------------------------------------------------------------

## Overview

本设计对 Pico-429 进行三项协同架构收敛：

1. **回归 0 槽位无持久化固件模型**：彻底移除单槽 Flash 持久化 (`flash_storage.rs`、`PROFILE_OP`、`ProfileRecord`、`ERR_FLASH` 与 `HARDWARE_RUNNING_MASK` XIP 互锁，并恢复 `memory.x` 全量 `4096K` Flash)，上电固定全 12 路 `Disabled` 静默状态，由上位机一次性下发配置。
2. **上位机 CLI 剪枝合并并升级 `apply` / `update`**：移除 `profile` 命令族与 `stream` 子命令；将 `apply <file.toml> [--paused]` 提为顶级命令并默认立即激活（带异常回滚）；将流式注入并入 `send`（去除冗余 `--speed`）；新增独立命令 `update` 实现周期发送期间的无断流热更新（支持旧字回读与 Label 漂移告警）。
3. **固件侧实现互斥式 `CyclicTx` 自主周期调度（每通道 `128` 槽位）**：每个 `TX` 通道严格互斥运行于 `FreeTx`（自由发包）或 `CyclicTx`（固件定时器自主发包）之一，基于精确 **722 PIO 周期 (`361 us` / `2888 us`)** 物理时序、`<= 1` 字硬件在途深度门控、`O(log N)` 索引最小堆（高频优先 EDF）、按周期升序的固件自动错峰、95% 双端总线带宽守恒与运行期单槽热更新，支持关闭串口或外部 `VSYS` 独立供电拔线后的脱机稳定发波。

--------------------------------------------------------------------------------

## Motivation & Problem Statement

在当前已落地的架构中存在以下实际痛点：

1. **单槽 Flash 带来不必要的系统复杂度**：实际台架与自动化测试几乎每次启动都会通过 `pico429 apply <file.toml>` 重新声明全板拓扑；单槽 Flash 引入的 `flash_storage.rs`（BootROM 关中断擦写）、`HARDWARE_RUNNING_MASK` XIP 互锁以及 `profile status/save/load/clear` 增加了维护负担与协议表面积，且多人共用测试台架时开机自动恢复到 `Paused` 的残留配置容易使后续工具状态判断产生混淆。
2. **CLI 命令存在冗余与重心偏移**：`profile apply` 挂在二级命令下操作繁琐；`stream` 与 `send` 本质上只是“发送 1 个字 vs 发送 N 个字”的差异，长期并存导致参数体系割裂。
3. **周期发送与脱机持续发波缺少固件原生支持**：若在上位机侧维持周期定时器，则 USB 串口 (`COMx`) 必须长期被上位机进程占用，且受 Windows/Linux 用户态调度抖动影响；若 `apply` 后关闭串口释放端口（保持 USB VBUS 供电）或接入外部 `VSYS` 供电并拔除 USB 线，现有固件无法继续自主周期输出 ARINC 429 总线信号。

--------------------------------------------------------------------------------

## Goals & Non-Goals

### Goals
*   **极简 0 槽位启动状态**：上电 12 路一律 `Disabled`，删除全部固件 Flash 读写代码、`HARDWARE_RUNNING_MASK` 互锁及死代码，恢复 `4096K` Flash 映射。
*   **精简扁平的上位机 CLI**：最终收敛为 `status`、`apply`、`set`、`run`、`stop`、`reset`、`send`、`listen`、`bit`、`update`、`mcp`、`bootsel`，并将 `DeviceManager::connect()` 改为按需同步通道流控信用以消减短命令握手延迟。
*   **脱机自主周期调度 (`CyclicTx`)**：每个通道支持最多 `128` 条独立周期的 ARINC 429 字，`apply` 下发并激活后可关闭主机串口（VBUS 供电）或经外部 `VSYS` 供电拔线独立运行。
*   **严格物理时序与无反转确定性调度**：
    *   对齐真实 **722 PIO 周期 (`36.1 bit`)** 物理耗时（`361 us` @ 100k / `2888 us` @ 12.5k）；
    *   通过硬件在途深度门控（`<= 1` 字在途）消除 8 深度 `FifoJoin::TxOnly` 硬件 FIFO 造成的低频阻塞高频优先级反转；
    *   使用 `O(log N)` 索引最小堆按 **EDF (`next_due` 最早) -> 高频优先 (`period_us` 更小) -> 槽位下标更小** 调度，降低 12 路满载单核 CPU 开销；
    *   首轮按 **周期升序 (`period_us` 从短到长)** 自动施加错峰偏移，保证高频字零启动黑屏。
*   **零断流热更新载荷 (`update`)**：通过独立命令 `pico429 update` 在通道运行期间原地替换指定槽位的 32-bit 429 字（借助在途门控，最坏物理生效延迟 `<= 1 word_time_us`），ACK 回传被替换的 `old_raw_word` 并对跨 Label 覆盖发出明确告警。
*   **严格模式互斥、独立错误码与双端 95% 带宽校验**：`CyclicTx` 与 `FreeTx` 互斥，新增 `ERR_CYCLIC_MODE` 明确区分模式冲突与 `Paused`/`Disabled`；上位机与固件 `ADD_CYCLIC_TX` 共同执行精确整数 `ppm` 95% 带宽准入上限校验。

### Non-Goals
*   **不支持同一通道 `CyclicTx` 与 `FreeTx` 混发抢占**：避免非周期突发流量破坏周期字确定性与调度逻辑复杂度翻倍。
*   **不在 TOML 中开放手动 `phase` 字段或语义化自动编码**：TOML 周期条目聚焦最简 `raw = "0x..."` + `period_ms`，相位偏移由固件全自动接管。
*   **不引入动态堆分配 (`alloc`)**：周期表全部使用 `.bss` 静态原地内存（`ConstStaticCell`），保持当前零堆 `no_std` 与单核架构。
*   **不在运行期热增删周期槽位或热修改 `period_ms`**：动态调整周期频率或增删条目通过更新 TOML 后重新 `apply` 完成；`update` 聚焦最常用的“保频改数据/状态字”场景。

--------------------------------------------------------------------------------

## Architecture Design

### 1. 0 槽位无持久化配置模型

*   删除 `crates/firmware/src/flash_storage.rs`；移除 `crates/firmware/src/main.rs` 中的 `flash_storage` 模块声明、开机读 Flash 逻辑及 `apply_profile()` 调用，初始化后直接派生 12 路 `Disabled` 任务。
*   恢复 `crates/firmware/memory.x` 中 `FLASH` 段长度从 `4088K` 至完整 `4096K`。
*   移除 `crates/firmware/src/channel.rs` 中的 `HARDWARE_RUNNING_MASK`、`apply_profile()`、`snapshot_pass_masks()`、`current_directions()` 与 `current_speeds()`，避免遗留死代码导致 `clippy -D warnings` 失败。
*   移除 `crates/firmware/src/driver/device.rs` 中置位/清除 `HARDWARE_RUNNING_MASK` 的逻辑。
*   移除 `crates/firmware/src/usb_service.rs` 中 `opcodes::PROFILE_OP` 分支、`HARDWARE_RUNNING_MASK` 互锁与不再使用的 `pack_12_channels` 导入。
*   移除 `crates/arinc429-core/src/protocol.rs`（及 `lib.rs` 重导出）中的 `opcodes::PROFILE_OP`、`profile_sub_ops` 模块、`ack_status::ERR_FLASH` 以及 `ProfileRecord` / `PROFILE_RECORD_LEN` / `PROFILE_MAGIC`（同步更新 `arinc429-core` 与 `pico429` 中对应单元测试）。

--------------------------------------------------------------------------------

### 2. 固件侧互斥式 `CyclicTx` 自主周期调度（每通道 `128` 槽位）

#### 2.1 模式互斥、单一真相源与生命周期
每个配置为 `TX` 的通道同时只能处于两种互斥模式之一：
*   **`FreeTx`（默认）**：`CYCLIC_ENTRY_COUNTS[ch] == 0`，只消费来自 `CHANNEL_TX_QUEUES[ch]` 的上行帧（对应 `pico429 send` 与 `bit`）。
*   **`CyclicTx`**：`CYCLIC_ENTRY_COUNTS[ch] >= 1`，仅运行固件内置周期调度器。

**单一无锁真相源 (`crates/firmware/src/channel.rs`)**：
*   用 `pub static CYCLIC_ENTRY_COUNTS: [AtomicU8; ACTIVE_CHANNEL_COUNT]` 统一记录每通道已装载的周期槽位数（`0..=128`），彻底消除单独掩码与私有计数器的双重状态漂移。
*   基于该数组提供 O(1) 无锁辅助函数：`channel_cyclic_count(ch) -> u8` 与 `channel_is_cyclic(ch) -> bool`。`ChannelDevice` 在每次清空或追加周期槽位时同步写入 `CYCLIC_ENTRY_COUNTS[ch]`（`Ordering::Release`）。

**状态保持与退出边界（对齐 RX `pass_mask`）**：
*   **`apply` 配置**：上位机直接下发 `CFGBATCH`（`reconfigure()` 内部已清空全部通道的周期表、`cyclic_util_ppm` 与 `CYCLIC_ENTRY_COUNTS[ch]`，并将 12 路置于干净 `Paused`/`Disabled`）；随后上传 RX `pass_mask` 并向目标 TX 通道依次下发 `ADD_CYCLIC_TX`，最后按需执行 `RUN`。
*   **`stop`（暂停）**：暂停 PIO 并清空普通 `CHANNEL_TX_QUEUES`，**保留已加载的周期表**；后续收到 `RUN` 时从当前时刻重新执行按周期升序错峰与建堆，继续周期发送。
*   **`RUN` 幂等性**：对已处于 `Active` 状态的 `CyclicTx` 通道再次下发 `RUN` 为幂等空操作，**不得重置运行中各槽位的 `next_due_ticks` 相位**。
*   **`reset` / `set` 重配 (`Configure`)**：清空对应通道的周期表（`CYCLIC_ENTRY_COUNTS[ch] = 0`、`cyclic_util_ppm = 0`）并退回 `FreeTx`。
*   **模式冲突拦截与流控隔离**：
    *   新增独立错误状态码 `ack_status::ERR_CYCLIC_MODE = 0x06`（不再混用 `ERR_MODE_CONFLICT`），同时在 `ChannelError` 中新增 `ChannelError::CyclicModeActive(u8)`。
    *   处于 `CyclicTx` 期间，若收到 `TX_RAW_WORD`、`ABORT_TX` (`PurgeTx`) 或 `STREAM_TX_DATA`：
        *   `TX_RAW_WORD` 与 `ABORT_TX` 直接回执 `ack_status::ERR_CYCLIC_MODE`（`ABORT_TX` 不得清空周期通道 FIFO）；
        *   `STREAM_TX_DATA` 通过内联 `try_emit_tx_stream_err` 节流上报 `ASYNC_EVENT`（`USB_CMD_RESP_QUEUE.len() < 16` 保留半数空间给 `CMD_ACK`，叠加 200 ms 冷却），防止突发流灌爆响应队列导致 `CMD_ACK` 静默丢失；
        *   上位机收到 `ERR_CYCLIC_MODE` 后明确提示该通道当前处于 `CyclicTx` 模式。
    *   **流控会计严格隔离**：`CyclicTx` 推送周期字时**严禁修改 `CUMULATIVE_CONSUMED_COUNTER[ch]` 或调用 `check_and_mark_credit_dirty()`**，防止污染 `FreeTx` 流控信用状态机（如需统计周期发包计数应使用独立计数器）。

#### 2.2 `.bss` 静态原地内存布局（`ConstStaticCell` 零栈拷贝 + `O(log N)` 索引最小堆）
```rust
pub const MAX_CYCLIC_PER_CH: usize = 128;

#[derive(Debug, Clone, Copy)]
pub struct CyclicEntry {
    pub raw_word: u32,
    pub period_us: u32,
    pub next_due_ticks: u64,
}

pub struct CyclicTable {
    pub entries: [CyclicEntry; MAX_CYCLIC_PER_CH],
    /// 二叉最小堆存放槽位下标 `0..cyclic_len`；`entries` 下标保持 TOML 声明顺序永不搬移，保证 `UpdateCyclicWord` 为 O(1)
    pub heap: [u8; MAX_CYCLIC_PER_CH],
}
```
*   **内存占用**：每条 `CyclicEntry` 占 `16 B`（自然对齐，无内部填充），单通道 `entries (2048 B) + heap (128 B) = 2,176 B`；12 通道共计 `26,112 B`（约 `25.5 KB`）。
*   对照 `crates/firmware/memory.x`（总 `RAM = 512 KB`，实测当前 Release `.bss = 74,620 B ≈ 74.6 KB`），扩容后 `.bss` 约 **`100.1 KB`**（占总 SRAM 不足 20%），仍余超过 `411 KB` 运行空间。
*   **真零栈分配约束 (`ConstStaticCell`)**：`12 × 2,176 B` 静态表严禁使用 `StaticCell::init(...)`（后者会在调用栈上先构造 2 KB 对象再 memcpy）；必须使用 `static_cell::ConstStaticCell<CyclicTable>` 在 `.bss` 段执行 `const` 零初始化，启动期通过 `.take()` 直接借出 `&'static mut CyclicTable` 交给对应的 `ChannelDevice`。

#### 2.3 调度算法：722 周期精确时序、周期升序错峰、硬件在途门控与 `O(log N)` 最小堆
由于 `Configure` 总是清空周期表回退 `FreeTx`，`CyclicTx` 模式**仅通过从 `Paused` 态接收 `Run` 进入**：
1. **真实 PIO 单字物理耗时 `word_time_us`（实证 722 周期）**：
   依据 `crates/firmware/src/pio_programs.rs` (`arinc429_tx_program`)：`pull(1) + 32×20(640) + set(1) + 16×5(80) = 722` PIO 周期（`36.1 bit/word`）。配合 `calculate_clkdiv_fixed`（150 MHz 下分频比精确为 `75.0` / `600.0`）：
   *   `100 kbps`（`2 MHz` PIO 时钟）：`word_time_us = 361 us`（理论物理极限 **`2770.083 Hz`**，95% 准入上限 **`2631.58 Hz`**，单条目最小允许周期 **`380 us`**）
   *   `12.5 kbps`（`250 kHz` PIO 时钟）：`word_time_us = 2888 us`（理论物理极限 **`346.260 Hz`**，95% 准入上限 **`328.95 Hz`**，单条目最小允许周期 **`3040 us`**）
2. **首轮按周期升序自动错峰（零启动黑屏）**：
   在 `Paused -> Active` 激活瞬间，记录基准 `start_now = Instant::now().as_ticks()`：
   *   先将有效槽位下标 `0..cyclic_len` 填入 `heap[0..cyclic_len]`，按 **`(period_us 升序, slot_idx 升序)`** 原地排序，按排序序号 `rank = 0..cyclic_len` 分配首轮起跑时间：
       $$\text{next\_due\_ticks}[\text{slot}] = \text{start\_now} + \text{Duration::from\_micros}(\text{rank} \times \text{word\_time\_us}).\text{as\_ticks}()$$
   *   **不变量证明**：在 95% 总线带宽约束 $\sum_{k=0}^{N-1} \frac{\text{word\_time\_us}}{\text{period\_us}_k} \le 0.95$ 下，由于按 $\text{period\_us}$ 升序排列，对任意第 $\text{rank}$ 个条目都有 $\frac{(\text{rank}+1)\cdot\text{word\_time\_us}}{\text{period\_us}_{\text{rank}}} \le \sum_{k=0}^{\text{rank}} \frac{\text{word\_time\_us}}{\text{period\_us}_k} \le 0.95$，因此必有 $\text{rank} \times \text{word\_time\_us} < 0.95 \times \text{period\_us} < \text{period\_us}$——高频信号永远在 `t ≈ 0` 立即发车，绝不会因排在大量低频字之后而被延迟到丢失首拍。
   *   随后再按调度全序 `(next_due_ticks, period_us, slot_idx)` 对 `heap[0..cyclic_len]` 执行一次线性 `O(N)` Floyd 建堆，并将硬件物理线忙截止时间初始化为 `next_wire_free_ticks = start_now`。
3. **调度主循环（`Active + Tx + CyclicTx` 分支，硬件在途深度 `<= 1`）**：
   维护 `next_wire_free_ticks: u64`，每轮迭代严格执行三阶段：
   *   **Phase 1（硬件总线防堆积门控）**：
       `now = Instant::now().as_ticks()`。由于 `FifoJoin::TxOnly` 硬件 FIFO 深度为 8，若不门控则瞬间连续 `try_push` 会把多条低频字预压入不可抢占的硬件 FIFO（在 12.5k 下造成长达 23 ms 优先级反转与热更新陈旧数据）。
       若 `now < next_wire_free_ticks`，先进入：
       `select(Timer::at(Instant::from_ticks(next_wire_free_ticks)), CHANNEL_CTRL_QUEUES[ch].receive()).await`；
       若被控制命令唤醒则优先执行 `handle_cmd` 并继续循环。只有当物理总线窗口空闲（硬件 FIFO 内无多字积压）时才进入 Phase 2 选字。
   *   **Phase 2（O(1) 窥视堆顶并等待到期）**：
       读取堆顶 `best_idx = self.cyclic.heap[0] as usize`（堆序为三层全序：`next_due_ticks` 最小 -> `period_us` 最小 -> `slot_idx` 最小）。
       *   `now = Instant::now().as_ticks()`；
       *   若 `entry.next_due_ticks > now`：进入 `select(Timer::at(Instant::from_ticks(entry.next_due_ticks)), CHANNEL_CTRL_QUEUES[ch].receive()).await`；被控制命令唤醒则优先执行 `handle_cmd`（`Stop` / `Reset` / `UpdateCyclicWord` 等）后重入主循环。
   *   **Phase 3（推送 PIO、更新物理线窗与 `O(log N)` 下沉）**：
       *   通过 `select(wait_push_isolated(self.sm.tx(), pio_idx, entry.raw_word), CHANNEL_CTRL_QUEUES[ch].receive()).await` 送出该字（**不得**修改 `CUMULATIVE_CONSUMED_COUNTER`）；
       *   若等待 FIFO 期间被控制命令打断，先处理控制命令再继续（不推进该槽位时间）；
       *   推送完成后记录 `push_now = Instant::now().as_ticks()`，更新总线窗口 `next_wire_free_ticks = push_now + Duration::from_micros(word_time_us).as_ticks()`；
       *   推进该槽位下一次到期时间：`next = entry.next_due_ticks + Duration::from_micros(entry.period_us as u64).as_ticks()`；
       *   **过载追赶风暴保护**：若 `next <= push_now`，钳位为 `push_now + period_ticks`；
       *   对堆顶执行 `sift_down(0)`（最多 $\lfloor \log_2 128 \rfloor = 7$ 次比较），将 12 路满载扫描耗时压缩一个数量级。

#### 2.4 运行期无断流热更新 (`UPDATE_CYCLIC_TX`)
*   `ChannelDevice` 在 Phase 1/2/3 任一等待点收到 `ChannelControlCmd::UpdateCyclicWord { slot_idx, raw_word }`：
    *   校验当前为 `ChannelDirection::Tx` 且 `(slot_idx as usize) < self.cyclic_len`；
    *   保存 `old_raw_word = self.cyclic.entries[slot_idx as usize].raw_word`，随后原地覆写 `self.cyclic.entries[slot_idx as usize].raw_word = raw_word;`；
    *   **不停止 PIO、不清空 FIFO、不重置 `period_us`、`next_due_ticks` 与 `heap`**；由于 Phase 1 门控保证硬件中最多仅有当前正在移出的 1 字，新字最迟在 `<= 1 word_time_us`（高速 `0.36 ms` / 低速 `2.89 ms`）后的下一次到期时刻必然生效；
    *   通过 `CTRL_DONE_SIGNALS[ch]` 返回 `CtrlResult { status: ack_status::OK, p0: slot_idx as u32, p1: old_raw_word }` 完成屏障确认（非 `Tx`/`CyclicTx` 模式返回 `ack_status::ERR_CYCLIC_MODE` / `ERR_MODE_CONFLICT`，非法槽位返回 `ack_status::ERR_INVALID_PARAM`）。

--------------------------------------------------------------------------------

### 3. 全二进制控制协议变更 (`crates/arinc429-core/src/protocol.rs`)

保持 `BINARY_FRAME_LEN = 16` 字节 `BinaryFrame` 结构不变，调整 `ack_status` 与 `opcodes`：

*   **`ack_status` 变更**：
    *   移除 `ERR_FLASH (0x04)`；
    *   新增 `ERR_CYCLIC_MODE = 0x06`（目标通道处于 `CyclicTx` 模式拒绝普通发流/清空，或目标通道未激活 `CyclicTx` 却收到热更新请求）。
*   **现有操作码语义对齐**：
    *   `QUERY_STATUS (0x08)`：沿用 `p1[16..28]`（12-bit 每通道状态标志位）。对 `RX` 通道维持表示 `is_masked`；对 `TX` 通道复用表示 **`is_cyclic`**（TX 与 RX 严格互斥，零额外 RPC 即可让 `status`、`bit`、`stream_words` 与 `mcp` 实时感知通道是否处于 `CyclicTx`）。
    *   `ABORT_TX (0x0B)`：命中 `CyclicTx` 通道时直接返回 `ack_status::ERR_CYCLIC_MODE`，不触碰硬件 FIFO。

| 操作码 | 数值 | 方向/对象 | 参数布局 (`BinaryFrame`) | 成功回执 (`CMD_ACK`) & 校验 |
| :--- | :--- | :--- | :--- | :--- |
| `PROFILE_OP` *(移除)* | ~~`0x09`~~ | — | — | 已移除，固件命中返回 `ERR_UNKNOWN_CMD` |
| `ADD_CYCLIC_TX` *(新增)* | `0x0D` | `CH0..=CH11` | `payload_0 = period_us` (`u32`), `payload_1 = raw_word` (`u32`) | ACK `payload_0 = assigned_slot_idx`, `payload_1 = cyclic_len`；仅允许 `Tx + Paused` 追加；超 `128` 返回 `ERR_BUFFER_FULL`；非 `Tx`/已 `Active` 返回 `ERR_MODE_CONFLICT`；`period_us < word_time_us` 或累计整数带宽 `cyclic_util_ppm + (word_time_us * 1_000_000).div_ceil(period_us) > 950_000` 返回 `ERR_INVALID_PARAM` |
| `UPDATE_CYCLIC_TX` *(新增)* | `0x0E` | `CH0..=CH11` | `payload_0 = slot_idx` (`u32`), `payload_1 = new_raw_word` (`u32`) | ACK `payload_0 = slot_idx`, `payload_1 = old_raw_word`；允许在 `Tx + CyclicTx` 的 `Active` 或 `Paused` 下无断流热改；`slot_idx >= cyclic_len` 返回 `ERR_INVALID_PARAM`；非 `Tx` 返回 `ERR_MODE_CONFLICT`；`FreeTx` 模式返回 `ERR_CYCLIC_MODE` |
| `QUERY_CYCLIC_STATUS` *(新增)* | `0x0F` | `CH0..=CH11` | `channel = ch` | 直接由 `CYCLIC_ENTRY_COUNTS` 无锁应答（不打断通道任务）：返回 `payload_0 = cyclic_len`, `payload_1 = word_time_us` |

> **控制屏障结构升级**：将 `CTRL_DONE_SIGNALS` 载荷由 `(u32, u32)` 升级为 `pub struct CtrlResult { pub status: u8, pub p0: u32, pub p1: u32 }`。保留现有 `STOP` / `RESET` / `ABORT_TX` 对 `(drained, total_handled)` 的返回语义，同时使 `ADD_CYCLIC_TX` / `UPDATE_CYCLIC_TX` 能够清晰回传 `ack_status` 与双 32-bit 结果载荷。

--------------------------------------------------------------------------------

### 4. TOML Schema 与上位机编译期校验 (`crates/pico429/src/profile.rs`)

#### 4.1 TOML 语法扩展
在现有 `[channel.CHx]` 下新增可选表数组 `[[channel.CHx.cyclic]]`，字段限定为 `raw` 与 `period_ms`：

```toml
description = "Cyclic Avionics Bench"

[channel.CH0]
direction = "TX"
speed = "high"

[[channel.CH0.cyclic]]
raw = "0xE048D013"
period_ms = 20        # 50 Hz（支持整数或浮点毫秒，如 0.5 表示 500 us）

[[channel.CH0.cyclic]]
raw = "0x80123401"
period_ms = 100       # 10 Hz

[channel.CH1]
direction = "RX"
speed = "high"
filter_mode = "none"
```

*   结构定义：`CyclicConfigEntry { pub raw: String, pub period_ms: f64 }`，启用 `#[serde(deny_unknown_fields)]` 防止拼写错误静默失效。
*   解析产物：`ParsedCyclicEntry { pub raw_word: u32, pub period_us: u32 }`。

#### 4.2 上位机前置校验（全部在 `apply` 发送 USB 指令前拦截，与固件完全对齐）
1. **方向约束**：仅 `direction = "TX"` 允许存在非空 `cyclic` 列表；`RX` 或 `Disabled` 通道出现 `[[channel.CHx.cyclic]]` 直接报错。
2. **槽位容量**：单通道条目数不得超过 `128`。
3. **原始字与周期合法性（先在 `f64` 域截断校验再转 `u32`）**：
   *   `raw` 必须合法解析为 `u32`（支持 `0x`/`0X` 十六进制与十进制）；
   *   `period_ms` 必须满足 `period_ms.is_finite() && period_ms > 0.0`；
   *   `rounded = (period_ms * 1000.0).round()` 必须在转 `u32` **之前**于 `f64` 域校验 `word_time_us as f64 <= rounded && rounded <= u32::MAX as f64`（防止超大浮点饱和截断为 `u32::MAX` 逃逸校验）。
4. **物理总线带宽守恒校验（与固件共用同一整数 `ppm` 不等式，95% 准入上限）**：
   依据 722 PIO 周期物理耗时 `word_time_us`（高速 `361 us` / 低速 `2888 us`，真实极限 `2770.08 Hz` / `346.26 Hz`），采用向上取整整数百万分比（`ppm`）校验：
   $$\text{entry\_ppm}_i = \left\lceil \frac{\text{word\_time\_us} \times 1\,000\,000}{\text{period\_us}_i} \right\rceil, \qquad \sum_{i=1}^{N} \text{entry\_ppm}_i \le 950\,000$$
   该约束自动推导出单字最小可用周期为高速 `380 us`（`<= 2631.58 Hz`）、低速 `3040 us`（`<= 328.95 Hz`），为单核协作式调度预留 5% 确定性余量；超限立即报错并打印该通道配置总占用率与等效速率，禁止下发。

--------------------------------------------------------------------------------

### 5. 上位机传输层、CLI 与 MCP 变更明细

#### 5.1 传输层按需流控同步 (`crates/pico429/src/transport/device.rs`)
*   **消除 `connect()` 12 路冗余握手**：移除 `DeviceManager::connect()` 末端的全量 `sync_all_credits()`（12 次串行 USB RPC），改为在 `stream_words_with_progress()` 与 `bit` 启动前按需调用 `sync_channel_credits(channel)`，使 `update`、`status`、`stop`、`run`、`reset` 等短命令耗时直接降低约 90%。
*   更新 `decode_channel_status_word` 从 `QUERY_STATUS` 的 `p1[16..28]` 解析 `TX` 通道的 `is_cyclic: bool` 与 `RX` 通道的 `is_masked: bool`；在 `FirmwareRejectedError` 与映射辅助函数中区分 `ERR_CYCLIC_MODE` 与 `ERR_MODE_CONFLICT`。

#### 5.2 CLI 移除命令 (`crates/pico429/src/main.rs`)
*   移除 `Commands::Profile(ProfileCommands)` 及对应实现与 `profile` 测试；
*   移除 `Commands::Stream(StreamArgs)`。

#### 5.3 新增 / 升级 CLI 命令 (`crates/pico429/src/main.rs`)

1. **`pico429 apply <PATH> [--paused]`**
   *   `<PATH>`：TOML 配置文件路径；
   *   `--paused`（别名 `--no-run`）：只写入硬件配置与周期表，使所有非 `Disabled` 通道停留在 `Paused`；**不传此参数时，配置完成后自动 `RUN` 激活所有非 `Disabled` 通道**（输出明确激活横幅与各通道周期槽位数及总线占用率）；
   *   执行顺序：先校验解析 TOML -> 下发 `CFGBATCH`（将 12 路全部重置为 `Paused`/`Disabled` 并同时清空全板旧周期表）-> `RESET_PASS_MASK(ALL)` + 按需 `upload_pass_mask` -> 逐条下发 TX `ADD_CYCLIC_TX` -> 若未传 `--paused`，对全部非 `Disabled` 通道执行 `run_channels(mask)`；
   *   **中途失败回滚**：若 `ADD_CYCLIC_TX` 或 `upload_pass_mask` 中途失败，尝试下发一次尽力而为的 `reset_channels(0x0FFF)` 清理半配置状态后再返回错误。

2. **`pico429 send`**（统一单次发送与批量流控发送）
   *   `-c, --channel <CHx>`：目标 `Active TX`（`FreeTx` 模式）通道；
   *   载荷参数组（使用 `clap` 严格互斥组：`--raw` 不得与 `-l`/`-d`/`--sdi`/`--ssm`/`--parity` 混用）：
       *   语义编码模式：`-l, --label <OCTAL>` + `-d, --data <VAL>` + `[--sdi 0..3] [--ssm 0..3] [--parity odd|even|none]`；
       *   原始字模式：`--raw <0x...>`；
   *   批量流控参数：
       *   `-n, --count <N>`（默认 `1`，校验 `N >= 1`，拒绝 `0`）；
       *   `--rate <HZ>`（可选，仅 `count > 1` 生效；未传时自动按硬件当前通道速率 `high=2770` / `low=346` 流控）；**不再保留冗余的 `-s/--speed` 参数**，避免与硬件真实波特率脱节；
   *   执行分支：`count == 1` 调用单帧 `TX_RAW_WORD`；`count > 1` 先调用 `query_status()` 前置拦截 `is_cyclic` 与非 `Active TX`，再按需 `sync_channel_credits(ch) + stream_words(...)`。若收到 `ERR_CYCLIC_MODE`，提示通道处于 `CyclicTx` 模式。

3. **`pico429 update`**（独立原地热更新命令）
   *   `-c, --channel <CHx>`：目标通道（需处于 `CyclicTx` 模式，`Active` 或 `Paused` 均可）；
   *   `--slot <IDX>`：周期槽位索引 `0..127`（对应 TOML 中该通道 `[[channel.CHx.cyclic]]` 的 0-based 声明顺序）；
   *   载荷参数组（与 `send` 一致的严格 `clap` 互斥组，`--raw` 不得与语义参数混用）：
       *   `--raw <0x...>`：直接指定新 32-bit 原始字；
       *   `-l, --label <OCTAL> -d, --data <VAL> [--sdi 0..3] [--ssm 0..3] [--parity odd|even|none]`：上位机编码为新 `u32` 后下发；
   *   执行逻辑：调用 `UPDATE_CYCLIC_TX`，无断流原地替换指定槽位数据，从 ACK `payload_1` 读取并打印 `Slot <idx>: 0x<OLD> -> 0x<NEW>`；若检测到 `old_raw_word` 与 `new_raw_word` 的八进制 ARINC Label 不一致，在标准输出打印醒目 `[WARN]` 提示检查是否因 TOML 增删条目导致 `--slot` 偏移。

4. **`pico429 status`**
   *   单次调用 `QUERY_STATUS` 即可从 `p1[16..28]` 直接获得每路 TX 通道的 `is_cyclic` 标志；
   *   仅对 `is_cyclic == true` 的 TX 通道按需查询 `QUERY_CYCLIC_STATUS(ch)` 获取精确槽位数并输出（如 `Active | TX | 100 kbps | Cyclic (4 slots)` vs `Active | TX | 100 kbps | Free`），全 `FreeTx` 场景零额外 RPC。

5. **`pico429 bit`**（`CyclicTx` 兼容性闭合）
   *   检查 `tx_info.is_cyclic`：若 `--auto-config=true`（默认）且目标 TX 通道处于 `CyclicTx`，明确打印提示并调用 `configure_channel` 将其重配退回 `FreeTx` 后执行环回测试；若 `--auto-config=false`，直接以 `CyclicTx` 冲突错误快速失败。

6. **MCP Server 对齐 (`crates/pico429/src/mcp/server.rs`)**
   *   在 `pico429_get_status` 中为 TX 通道输出 `"tx_mode": "cyclic" | "free"`，并在 `"cyclic"` 时附带 `"cyclic_slots"` 数量；
   *   `pico429_send_word`、`pico429_stream_send` 与 `pico429_abort_stream` 明确透传 `ERR_CYCLIC_MODE` 语义，避免将周期模式冲突误报为通道暂停。

--------------------------------------------------------------------------------

## Detailed Implementation Checklist

| 模块 / 文件 | 改动内容 |
| :--- | :--- |
| `crates/arinc429-core/src/protocol.rs` & `lib.rs` | 移除 `PROFILE_OP`、`profile_sub_ops`、`ERR_FLASH`、`ProfileRecord`、`PROFILE_MAGIC`、`PROFILE_RECORD_LEN`；新增 `ERR_CYCLIC_MODE (0x06)`、`ADD_CYCLIC_TX (0x0D)`、`UPDATE_CYCLIC_TX (0x0E)`、`QUERY_CYCLIC_STATUS (0x0F)`；更新协议单元测试 |
| `crates/arinc429-core/tests/stream_protocol_tests.rs` | 移除失效的 `ProfileRecord` 用例，补充新操作码及 `ERR_CYCLIC_MODE` 编解码测试 |
| `crates/firmware/src/flash_storage.rs` | **删除文件** |
| `crates/firmware/memory.x` | 恢复 `FLASH` `LENGTH = 4096K` |
| `crates/firmware/src/main.rs` | 移除 `flash_storage` 模块、开机读 Flash 及 `apply_profile`；使用 `static_cell::ConstStaticCell` 在 `.bss` 原地零初始化 `12 × CyclicTable` 并借给 12 个 `ChannelDevice` |
| `crates/firmware/src/channel.rs` | 移除 `HARDWARE_RUNNING_MASK`、`apply_profile`、`snapshot_pass_masks`、`current_directions`、`current_speeds`；新增 `MAX_CYCLIC_PER_CH = 128`、`CyclicEntry`、非泛型 `CyclicTable`（`bool` 直比堆操作与错峰建堆，消除 12 路泛型膨胀）、`CYCLIC_ENTRY_COUNTS: [AtomicU8; 12]`、`CtrlResult`、`ChannelError::CyclicModeActive`、`ChannelControlCmd::{AddCyclicTx, UpdateCyclicWord}`；在 `send_to_channel_tx` 拦截 `CyclicTx` 写入 |
| `crates/firmware/src/driver/device.rs` | 移除 `HARDWARE_RUNNING_MASK`；在 `ChannelDevice` 持有 `&'static mut CyclicTable`、`cyclic_len` 与 `cyclic_util_ppm`；实现 722 周期 (`361 us`/`2888 us`) 整数 `ppm` 校验、`<= 1` 在途门控、委托 `CyclicTable` 的周期调度（不修改 `CUMULATIVE_CONSUMED_COUNTER`）、`RUN` 幂等保持相位、`stop` 保留周期表、`reset`/`Configure` 清理周期表、`PurgeTx` 拒绝 `CyclicTx`、`UpdateCyclicWord` 返回 `old_raw_word` |
| `crates/firmware/src/usb_service.rs` | 移除 `PROFILE_OP` 分支、`HARDWARE_RUNNING_MASK` 及 `pack_12_channels` 导入；`QUERY_STATUS` `p1[16..28]` 复用 TX `is_cyclic`；无锁响应 `QUERY_CYCLIC_STATUS`；处理 `ADD_CYCLIC_TX` / `UPDATE_CYCLIC_TX` / `ABORT_TX`；在 `usb_cdc_rx_task` 内联 200 ms 节流上报 `STREAM_TX_DATA` 拒收事件防 `USB_CMD_RESP_QUEUE` 溢出 |
| `crates/pico429/src/profile.rs` | 新增 `CyclicConfigEntry` (`raw`, `period_ms`) 与 `ParsedCyclicEntry` (`raw_word`, `period_us`)；实现方向/上限(`128`)/`f64` 防饱和范围校验/整数 `ppm` 95% 带宽校验 (`380 us`/`3040 us`) |
| `crates/pico429/src/transport/device.rs` | 移除 5 个 `profile_*` 方法与 `connect()` 全量 `sync_all_credits()`；解码 `is_cyclic` 与 `ERR_CYCLIC_MODE`；新增 `add_cyclic_tx`、`update_cyclic_word`（返回 `old_raw_word`）、`query_cyclic_channel`；扩展 `apply_profile_toml` 含失败尽力回滚 |
| `crates/pico429/src/main.rs` | 移除 `Profile` 与 `Stream`；新增顶级 `Apply`（默认激活，带 `--paused`）与 `Update`（打印旧/新字与跨 Label 告警）；扩展 `Send`（严格互斥 `--raw`，去除 `--speed`，拒绝 `-n 0`）；升级 `Status`（零冗余查询显示 Cyclic 槽位数）与 `Bit`（自动重配退回 `FreeTx`） |
| `crates/pico429/src/mcp/server.rs` | `pico429_get_status` 暴露 `tx_mode` 与 `cyclic_slots`；`send_word` / `stream_send` / `abort_stream` 透传 `ERR_CYCLIC_MODE` |
| `crates/pico429/tests/streaming_tests.rs` | 替换因移除 `ProfileRecord` / 调整状态引起的测试，新增 TOML `cyclic` 解析、95% `ppm` 边界与 `f64` 溢出拦截、`send` / `update` 参数互斥及 `-n 0` 校验测试 |
| `profiles/*.toml` & `README.md` & `docs/*.md` | 更新示例（增加带 `[[channel.CH0.cyclic]]` 示例文件），同步全部 CLI 命令、95% 速率上限与脱机供电说明 |

--------------------------------------------------------------------------------

## Verification Plan

1. **静态检查与主机自动化测试**：
   *   `cargo clippy -p arinc429-core -p pico429 --all-targets -- -D warnings`
   *   `cargo clippy -p pico-429-firmware --target thumbv8m.main-none-eabihf -- -D warnings`
   *   `cargo xtask ci`（覆盖 `arinc429-core`、`pico429` 单元测试与 Release 固件编译，重点验证：`380 us` 通过 vs `379 us` 拦截、`3040 us` 通过 vs `3039 us` 拦截、`f64` 超大值拒绝、`send` 参数互斥与 `-n 0` 拦截）
2. **固件 SRAM / Flash 容量实测**：
   *   `arm-none-eabi-size` / `cargo size` 验证 Release 固件 `.bss` 与 `.text` 增量符合预期（`.bss` 预期从 `74.6 KB` 增加约 `25.5 KB` 至 `~100.1 KB`，总占用显著低于 `512 KB` SRAM）。
3. **RP2350 真机烧录与硬件环回验证 (`COM5` `CH0 -> CH1`)**：
   *   烧录新固件并重装全局工具：`cargo xtask host install`
   *   **0 槽位上电检查**：断电重插后执行 `pico429 status`，确认 12 路全部 `Disabled`。
   *   **`apply` 自动激活、高频优先错峰与防 FIFO 反转验证**：准备低速 `12.5 kbps` TOML（在 `CH0` 先声明 10 条 `1 Hz` 槽位、末尾声明 1 条 `50 Hz` 槽位，再配合 `CH1 RX`），执行 `pico429 apply <file.toml>`，通过 `listen -c CH1` 验证 `50 Hz` 槽位在首轮即抢先发车无 29 ms 启动黑屏，且不会被 10 条 `1 Hz` 齐发塞满 8 深度硬件 FIFO 造成丢拍。
   *   **模式互斥、`ERR_CYCLIC_MODE` 与 `stop`/`run` 保留**：对 `CH0` 执行 `pico429 send -c CH0 --raw 0x...` 与 `send -c CH0 --raw 0x... -n 100` 验证均被明确以 `CyclicTx` 拒绝；执行 `stop CH0` 后停止发波，再 `run CH0` 后验证周期发波自动恢复（对运行中通道再次 `run CH0` 不扰动相位）。
   *   **`update` 原地热更新与 Label 漂移告警**：在 `CH0` 周期发波期间执行 `pico429 update -c CH0 --slot 0 --raw 0x...`（先同 Label 改数据，再跨 Label 测试），确认回显 `0xOLD -> 0xNEW`、跨 Label 打印 `[WARN]`、无停顿断流即切换新字，且其余槽位周期不受影响。
   *   **`bit` 兼容与全速回归**：在 `CH0` 处于 `Active CyclicTx` 时直接运行 `pico429 bit --count 10000`，确认 `--auto-config` 自动将其重配退回 `FreeTx` 并 100% 通过；再验证 `pico429 send -n 10000` 保持全速无丢帧。
