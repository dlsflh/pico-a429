# Pico-429 单核 USB 批处理与 RX/TX 缓冲吞吐优化设计

*   **Author:** lihan
*   **Status:** Approved
*   **Date:** 2026-11-26

--------------------------------------------------------------------------------

## Overview

本设计在不改变单核执行器模型、不修改 16 字节二进制帧线缆格式、不改动硬件的前提下，通过对固件片上缓冲深度、USB CDC 批量拼包上限与上位机串口收发缓冲进行协同扩容与改造，消除 12 通道 `100 kbps` 满负载单工并发（总有效负荷 `33,336 words/s ≈ 521 KB/s`）场景下的软件丢帧与小包往返调度瓶颈。

## The Problem

当前实现经实机测试与源码审计，在低路数测试（如 `CH0 -> CH1` 1000 帧环回）中可跑出 `2756.3 words/s`（理论极限 `2778 words/s` 的 99.2%），但在迈向“全板 12 路全部处于 100 kbps 满负载连续单工收/发”的最严酷场景时，存在四项明确的软件层瓶颈：

1. **RX 共享队列过浅且存在静默覆盖丢帧**：全部 12 路 RX 通道共用深度仅 `64` 帧的 `PubSubChannel`，按 12 路满收 `33,336 words/s` 折算，缓冲区仅能吸收 `1.9 ms` 的上位机轮询/调度停顿；且接收热路径使用立即覆写发布，一旦发生短暂拥塞会无声覆盖未读历史帧而不上报任何异常。
2. **上下行 USB 写合包上限仅 `64 B`（4 帧），任务切换与系统调用过于频繁**：固件上行批处理缓冲与上位机串口写入线程批处理缓冲均限制在 `64 B`，12 路满负载下每秒各自触发约 `8,334` 次异步任务调度或 OS `WriteFile` 系统调用，易受操作系统线程唤醒抖动影响。
3. **Credit 批刷新缓冲区只有 `64 B`（4 帧）**：12 路同时上报信用时单次刷新会被切分为 3 个独立 USB 包写出；固件 USB RX 暂存缓冲区（`1024 B`）在面对上位机大包写入时余量偏窄。
4. **上位机流控与读缓冲规格停留在低并发基线**：串口读缓冲 `1024 B` 只能承接不足 `2 ms` 的全速回流数据，且 `2048` 容量的进程内广播通道在 `12` 路并发时仅有约 `61 ms` 容差。

同时，实测当前 Release 固件 `.bss` 静态内存仅占用 `17.2 KB`（`512 KB` 总 SRAM 的 `3.4%`），片上尚余超过 `494 KB` 空闲 SRAM 可用于上述结构化扩容。

## Goals

*   **消除 RX 静默覆盖丢帧**：将跨通道 RX 队列替换为非覆盖有界队列并扩容至可吸收超过 `100 ms` 12 路满负载洪峰的深度，同时对任何溢出事件实现显式计数与异步告警上报。
*   **降低 USB/串口包调度与系统调用密度**：将固件上行、上位机下行以及固件信用汇总的非阻塞贪心合包上限统一放大至与满速突发匹配的尺寸，同时保持空载/低负载单帧延迟不变（不引入凑包等待定时器）。
*   **避免引发 TX Bufferbloat（缓冲膨胀）**：只将高速通道 TX 队列与流控信用窗口适度翻倍以平滑主机发包抖动，低速通道保持原有深度，确保闭环或紧急停机时最大队列滞留时间控制在 `100 ms` 以内。
*   **维持控制面与数据面绝对隔离**：保留 `cmd_queue` 严格抢占 `stream_queue` 及固件 `CHANNEL_CTRL_QUEUES` 独立优先响应机制，确保满负载流控下 `stop`、`reset`、`status` 命令不阻塞。
*   **兼容现有协议与工具链**：不更改 16 字节 `BinaryFrame` 格式、`opcodes` 编码、TOML Schema 及 CLI/MCP 对外行为。

## Non-Goals

*   **不引入双核（Core 1）异步执行器**：`150 MHz` 单核处理 12 路 ARINC 429 平均每字仍有约 `4,500` 个时钟周期预算，且硬件 PIO 8-word 单工 FIFO 提供 `2.88 ms` 硬件缓冲；双核会破坏单核关中断 `Flash` XIP 安全模型并增加跨核自旋锁复杂度，不在本次设计范围内。
*   **不在应用层引入双缓冲 Ping-Pong 任务拆分**：上游大容量 RX 队列本身已承担后台积压缓冲职责，在 `write_packet(64 B)` 接口粒度下拆分编码与发送双任务仅节省微秒级拷贝耗时，不引入额外任务状态机。
*   **不引入 Nagle 式定时凑包延迟**：所有 USB 合包必须采用即时非阻塞排空（有 1 帧即发，不等待超时凑满）。
*   **不做硬件改版**：不涉及 RP2350B 48-GPIO 引脚扩展或外挂 CH347 / W5500 桥接芯片。

## Architecture & Trade-offs

1. **RX 从 `PubSubChannel` 退化为单一消费者 `Channel`**：目前整个固件仅 `usb_cdc_tx_task` 唯一消费入站 ARINC 帧，不需要多订阅者广播拓扑。改用标准 FIFO `Channel` 并配合非阻塞 `try_send`，既省去多游标状态开销，又把满溢策略从“静默覆盖旧帧”转变为“显式拒绝 + 通道级溢出计数”。
2. **TX 信用窗口收敛至中等深度而非无限扩容**：纯开环发波可受益于更深队列，但 `TX_RAW_WORD` 单字指令与 `stream` 在同一通道内按物理总线 FIFO 顺序发射。将高速上限控制在适中幅度（对应 `< 100 ms` 满窗排队时间），低速保持不变，可在抗主机调度抖动与控制单帧/低速滞后时间之间取得平衡。
3. **非阻塞贪心写缓冲保持低延迟兼容**：固件与上位机写缓冲扩至 `1024 B`（最多 64 帧）仅提高上限，单帧到达立即写出 `16 B`，不会影响当前实测约 `1.8 ms` 的单帧往返延迟。

## Open Questions

当前无阻塞性未决问题。以下仅记录可选后续观察项：若未来需要通过 `QUERY_STATUS` 直接读取固件累计 `RX_DROPPED` 数值，届时可另行扩展命令回执字段；本阶段先采用现有 `ASYNC_EVENT`（`ERR_BUFFER_FULL`）节流告警，保持 100% 协议向后兼容。

--------------------------------------------------------------------------------

## Detailed Implementation Plan

### 1. 受影响文件与改造清单

#### 1.1 固件共享队列与状态层（[channel.rs](file:///c:/Users/lihan/Work/pico-429/crates/firmware/src/channel.rs)）
*   **TX 队列扩容**：
    *   将 `TX_QUEUE_INIT` 与 `CHANNEL_TX_QUEUES` 容量从 `128` 调整为 `256`（`Channel<CriticalSectionRawMutex, u32, 256>`，12 路共占用 `12 KB` SRAM）。
    *   将 `check_and_mark_credit_dirty` 中的高速信用阈值从 `32` 调整为 `64`（保持满窗 1/4 阈值上报，低速维持 `8` 不变）。
*   **RX 共享通道替换与溢出统计**：
    *   移除 `use embassy_sync::pubsub::PubSubChannel;` 未使用导入（确保通过 `clippy -D warnings`），将 `GLOBAL_RX_PUBSUB: PubSubChannel<CriticalSectionRawMutex, InboundArincFrame, 64, 1, 12>` 替换为 `pub static GLOBAL_RX_QUEUE: Channel<CriticalSectionRawMutex, InboundArincFrame, 4096>`（约占用 `48.0 KB` SRAM，提供约 `122 ms` 全负荷容差）。
    *   新增 `pub static DROPPED_RX_FRAMES: [AtomicU32; ACTIVE_CHANNEL_COUNT]` 与 `pub static RX_OVERFLOW_DIRTY_MASK: AtomicU16`；不额外新建 `Signal`，复用现有的 `CREDIT_SIGNAL` 唤醒发送任务，使 `usb_cdc_tx_task` 保持 `select4` 结构不变。
    *   定义语义与辅助函数 `pub fn record_rx_drop(channel_id: u8)`：
        *   先执行边界守卫 `if (channel_id as usize) >= ACTIVE_CHANNEL_COUNT { return; }`；
        *   `DROPPED_RX_FRAMES[channel_id as usize]` 采用**开机以来单调累计**语义（与 `DROPPED_TX_WORDS` 一致，不因 `Stop`/`Reset`/`Configure` 或串口重连清零）；
        *   置位 `RX_OVERFLOW_DIRTY_MASK` 中对应 bit `1u16 << channel_id`，并调用 `CREDIT_SIGNAL.signal(())`。

#### 1.2 固件通道驱动热路径（[driver/device.rs](file:///c:/Users/lihan/Work/pico-429/crates/firmware/src/driver/device.rs)）
*   更新顶部 `use crate::channel::{...}` 导入列表：移除 `GLOBAL_RX_PUBSUB`，引入 `GLOBAL_RX_QUEUE` 与 `record_rx_drop`。
*   在 `ChannelDevice::run` 中移除 `let publisher = GLOBAL_RX_PUBSUB.immediate_publisher();`。
*   RX 路径通过 `pass_mask_matches` 后，调用 `if GLOBAL_RX_QUEUE.try_send(frame).is_err() { record_rx_drop(self.channel_id); }`。

#### 1.3 固件 USB CDC 服务与流控上限（[usb_service.rs](file:///c:/Users/lihan/Work/pico-429/crates/firmware/src/usb_service.rs)）
*   更新顶部 `use crate::channel::{...}` 导入列表：移除 `GLOBAL_RX_PUBSUB`，引入 `DROPPED_RX_FRAMES`、`GLOBAL_RX_QUEUE` 与 `RX_OVERFLOW_DIRTY_MASK`。
*   **USB RX 接收侧**：将 `usb_cdc_rx_task` 中的 `AlignedStreamBuf` 从 `[0u8; 1024]` 扩至 `[0u8; 2048]`，提高 USB RX 读入与重同步滑窗的缓冲余量。
*   **USB TX 批量拼包侧**：
    *   `usb_cdc_tx_task` 中移除 `GLOBAL_RX_PUBSUB.subscriber()`，保持 `select4` 四个分支并将第 4 分支替换为 `GLOBAL_RX_QUEUE.receive()`。
    *   将 `AlignedBatchBuffer` 从 `[0u8; 64]` 扩至 `[0u8; 1024]`（最多聚合 `64 帧 × 16 B`），在 `Either4::Fourth` 分支内通过 `while offset + BINARY_FRAME_LEN <= bin_batch_buf.0.len()` 循环调用 `if let Ok(next_frame) = GLOBAL_RX_QUEUE.try_receive()` 非阻塞排空待发帧后，一次提交给 `cdc_sender_write_all`。
*   **Credit 批刷新侧**：
    *   将 `flush_dirty_credits`、`broadcast_initial_credits` 与 `opcodes::SYNC_CREDITS` 中高速通道（`hs == true`）的 `ceiling` 统一从 `128` 改为 `256`（低速仍为 `32`）。
    *   将 `flush_dirty_credits` 与 `broadcast_initial_credits` 内的本地发送缓冲 `buf` 从 `[0u8; 64]` 扩至 `[0u8; 192]`（`12 × 16 B`），同步将 `flush_dirty_credits` 中的 `chunk_channels` 与 `chunk_handled` 从 `[0u8; 4]` / `[0u32; 4]` 扩至 `[0u8; ACTIVE_CHANNEL_COUNT]` / `[0u32; ACTIVE_CHANNEL_COUNT]`（`12`），并移除两函数循环内的 `if offset == 64` 提前分段写出分支。
    *   `broadcast_initial_credits` 在写出全部 12 通道（`192 B`）后移除末尾 `else { sender.write_packet(&[]) }` 分支：因 `BinaryFrame` 依赖 `0xAA 0x55` 同步头定界且上位机串口按连续字节流解帧，故意省略尾部 ZLP，避免额外 USB 空包开销。
*   **独立 RX 溢出节流告警函数 `flush_rx_overflows`**：
    *   不复用 `flush_dirty_credits` 的 `buf`，新增独立函数 `flush_rx_overflows(sender)`，在 `usb_cdc_tx_task` 主循环顶部及 `Either4::Second(())` 分支中紧随 `flush_dirty_credits` 调用（即使 `CREDIT_DIRTY_MASK == 0` 的纯 RX 场景也能及时触发上报）。
    *   函数内若 `!sender.dtr()`，直接清零 `RX_OVERFLOW_DIRTY_MASK` 后返回（与 `CREDIT_DIRTY_MASK` 断线清理策略一致）。
    *   使用静态节流时间戳（`static LAST_OVERFLOW_FLUSH_MS: AtomicU64` 或 `embassy_time::Instant::now().as_millis()` 比较）限制最小上报间隔为 **`200 ms`**：冷却期内保留 `RX_OVERFLOW_DIRTY_MASK` 不清零、不发包；超过 `200 ms` 后使用 `RX_OVERFLOW_DIRTY_MASK.swap(0, Ordering::AcqRel)` 取出掩码，在独立本地数组 `let mut buf = [0u8; 192]`（`12 × 16 B`）中按通道读取 `let total_dropped = DROPPED_RX_FRAMES[ch].load(Ordering::Relaxed)`，打包为 `BinaryFrame::new_full(frame_types::ASYNC_EVENT, ch, ack_status::ERR_BUFFER_FULL, 0, total_dropped, 0)` 后一次性调用 `cdc_sender_write_all` 写出（仅通过原子读取与现有 USB TX 路径异步上报，避免在 RX 热路径竞争 `USB_CMD_RESP_QUEUE`）。若 `cdc_sender_write_all` 返回 `Err`，将未写出的掩码位写回 `RX_OVERFLOW_DIRTY_MASK.fetch_or(mask, Ordering::Release)`。

#### 1.4 上位机流控调度器（[scheduler.rs](file:///c:/Users/lihan/Work/pico-429/crates/pico429/src/transport/scheduler.rs) & [streaming_tests.rs](file:///c:/Users/lihan/Work/pico-429/crates/pico429/tests/streaming_tests.rs)）
*   `ChannelSpeed::High100k.default_credit_ceiling()` 从 `128` 改为 `256`。
*   `ChannelFlowState::default()` 的 `ceiling` 与 `reported_available_slots` 默认初值从 `128` 改为 `256`。
*   将 `ChannelScheduler::sync_baseline` 中的 `lock.speed = if ceiling >= 128` 改为 `if ceiling >= 256 { ChannelSpeed::High100k } else { ChannelSpeed::Low12k5 }`（与固件高速 `256` / 低速 `32` 对齐）。
*   更新 [streaming_tests.rs](file:///c:/Users/lihan/Work/pico-429/crates/pico429/tests/streaming_tests.rs) 中全部 4 处硬编码 `128` 的既有测试（`test_scheduler_dynamic_credit_ceiling_and_watermarks`、`test_scheduler_sync_and_no_credit_leak`、`test_scheduler_abort_interrupts_waiter_and_resets`、`test_multichannel_independent_concurrency`），将 `128` 基准窗口参数与 `reset_after_abort(128, 1128)` / `sync_baseline(128, ...)` 同步调整为 `256`（及 `reset_after_abort(256, 1256)`），并新增单测验证 `sync_baseline` 在 `32 / 128 / 256` 边界的速率判定。

#### 1.5 上位机串口读写与广播容量（[transport/device.rs](file:///c:/Users/lihan/Work/pico-429/crates/pico429/src/transport/device.rs)）
*   **读线程优化**：`raw_buf` 从 `[0u8; 1024]` 扩至 `[0u8; 4096]`；`stream_buf` 初始容量从 `4096` 扩至 `8192`，同步将异常残余截断阈值（`device.rs:331`）从 `stream_buf.len() > 8192` 提高至 **`16384`**（保持 `2 × 初始容量` 以避免每次读 4096 B 时频繁触发堆重分配）；`broadcast::channel::<BinaryFrame>` 容量从 `2048` 扩至 `8192`。
*   **写线程优化**：将 `WriteQueues::stream_queue` 初始容量从 `VecDeque::with_capacity(512)` 扩至 **`1024`**；`writer_thread` 中的 `batch_buf` 从 `[0u8; 64]` 扩至 `[0u8; 1024]`，当 `cmd_queue` 为空时流合包循环上限从 `count < 4` 调整为 `count < 64`（最多单次提交 `64 帧 × 16 B = 1024 B`）。`if let Some(cmd) = q.cmd_queue.pop_front()` 分支仍优先于 `else` 流批处理分支，保持严格抢占。
*   **RX 溢出异步事件处理**：在读线程 `frame_types::ASYNC_EVENT` 分支中，对 `frame.flags == ack_status::ERR_BUFFER_FULL` 使用 `warn!("Pico-429 RX queue overflow on CH{}: total dropped={}", frame.channel, frame.payload_0)` 单独记录（避免与 `device.rs:310` 通用 `warn!` 重复打印），且**不调用 `r_scheduler.abort_channel(...)`**，确保不中止任何通道（含 `frame.channel` 本身及其他通道）的流任务；在 `streaming_tests.rs` 或 `device.rs` 单元测试中补充验证 `ERR_BUFFER_FULL` 不会中止活跃流状态。

---

### 2. SRAM 内存增量预算

（注：本表采用二进制换算 `1 KB = 1024 B`。）

| 静态分配对象（均计入 `.bss`） | 调整前 | 调整后 | 增量 |
| :--- | :---: | :---: | :---: |
| `GLOBAL_RX_QUEUE`（4096 × ~12 B） | `~0.8 KB` (`PubSub 64`) | `~48.0 KB` | `+47.2 KB` |
| `CHANNEL_TX_QUEUES`（12 × 256 × 4 B） | `6.0 KB` | `12.0 KB` | `+6.0 KB` |
| 溢出计数、脏掩码与节流时间戳（`48 + 2 + 8 B`） | `0 B` | `58 B` (`< 0.1 KB`) | `+0.06 KB` |
| USB 异步任务跨 `.await` 驻留缓冲（`AlignedStreamBuf` / `AlignedBatchBuffer` / `credit` 与 `overflow` 数组，实际驻留 `.bss` 任务区） | `~1.15 KB` | `~3.56 KB` | `+2.41 KB` |
| **`.bss` 总计影响（相对 `512 KB` 总 SRAM）** | `17.2 KB` (`3.4%`) | **`~72.9 KB`（占 512 KB 的 `14.2%`）** | **`+55.7 KB` (`+10.9%`)** |

---

### 3. 验证计划

1. **宿主机单测与静态检查**：
   * 更新并运行 `cargo test -p arinc429-core -p pico429`（涵盖已升级 `256` 高速信用窗口的 `streaming_tests`、新增 `sync_baseline` 边界测试及 `ERR_BUFFER_FULL` 非中止流验证），全部用例零失败、零跳过。
   * 运行 `cargo clippy -p arinc429-core -p pico429 --all-targets -- -D warnings`、`cargo clippy -p pico-429-firmware --target thumbv8m.main-none-eabihf -- -D warnings` 与 `cargo xtask ci`，均以退出码 `0` 通过。
   * 运行 `size target/thumbv8m.main-none-eabihf/release/pico-429-firmware`，实测 `.bss <= 80 KB`（对应预算 `~72.9 KB` 预留 `~7 KB` 编译器对齐与任务开销裕量，占 `512 KB` 总 SRAM `<= 15.6%`）。
2. **真机烧录与基准回归**：
   * 通过 SWD 探针（`cargo xtask fw flash --swd`）烧录后，在 `CH0 -> CH1` 环回下执行 `pico429 bit --tx CH0 --rx CH1 --count 10000`：要求 Phase 1 平均 RTT `<= 2.5 ms`（与现行 `1.86 ms` 基线无明显退化），Phase 2 连续流达到 `>= 2740 words/s`、`Exact Match = 9992`、`Parity OK = 9992`、`Lagged = 0`。
3. **多通道满载流控与控制面抢占验证**：
   * 配置物理环回对 `CH0(TX, high) -> CH1(RX, high)` 与其余 10 路（或可用台架全配为 `TX/RX high` 并激活），借助 `mcp serve` 或多任务并发在 `CH0` 上以 `2778 Hz` 全速发流、其余可用 `TX` 通道同步全速发流持续 `10 s`：要求期间无 `ERR_BUFFER_FULL` 告警、`CH1` 零漏帧，并在满速发流中途执行 `pico429 status` 与 `pico429 stop`，要求控制命令往返响应 `< 50 ms`（`0` 超时、`0` 失败）。
