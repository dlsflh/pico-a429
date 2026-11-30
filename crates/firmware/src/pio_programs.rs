//! PIO 汇编程序定义 (RP2350 / RP2040)
//!
//! 在静态通道方向拓扑下，TX 与 RX 程序独立运行于专用状态机：
//! - 发送驱动 (TX: 10 指令): 统一运行于 20 周期/bit (2 MHz / 250 kHz)，严格满足 50% BPRZ 占空比与 >=4.1-bit 间隙；
//! - 接收驱动 (RX: 22 指令): 统一运行于 20 周期/bit (2 MHz / 250 kHz)，具备 3.4-bit 自愈间隙检测、脉冲中段二次采样及 `0b11` 双高故障硬件拦截。
//! - 单块 PIO 内存总计 10 + 22 = 32 / 32 指令，完美常驻！

use embassy_rp::pio::program::{
    Assembler, InSource, JmpCondition, MovDestination, MovOperation, MovSource, OutDestination,
    Program, SetDestination,
};

/// ARINC 429 差分 BPRZ 发送状态机程序 (严格占用 10 条指令，运行于 1 bit = 20 PIO 周期)
///
/// 严格满足 1 bit = 20 个 PIO 周期 (100k 时目标主频 2 MHz, 12.5k 时目标主频 250 kHz):
/// - 逻辑 1: 前半周 10 周期输出 0b01 (TX_A 高, TX_B 低), 后半周 10 周期输出 0b00 (Null)
/// - 逻辑 0: 前半周 10 周期输出 0b10 (TX_A 低, TX_B 高), 后半周 10 周期输出 0b00 (Null)
/// - 利用 `jmp !osre`（配合 `shift_out.threshold = 32`）省去循环计数器 `set x, 31`
/// - 字间隙: 发送完毕后自动延时 80+ 周期 (>= 4.0 bit 标准 ARINC 429 Inter-word Gap)
pub(crate) fn arinc429_tx_program() -> Program<32> {
    let mut a = Assembler::<32>::new();
    let mut wrap_target = a.label();
    let mut bit_loop = a.label();
    let mut send_zero = a.label();
    let mut emit_null = a.label();
    let mut wrap_source = a.label();
    let mut gap_loop = a.label();

    a.bind(&mut wrap_target);
    a.pull(false, true); // [0] get_word: pull block
    a.bind(&mut bit_loop);
    a.out(OutDestination::Y, 1); // [1] out y, 1
    a.jmp(JmpCondition::YIsZero, &mut send_zero); // [2] jmp !y, send_zero
    a.set_with_delay(SetDestination::PINS, 0b01, 8); // [3] send_one: 9 cyc + jmp = 10 cyc
    a.jmp(JmpCondition::Always, &mut emit_null); // [4] jmp emit_null
    a.bind(&mut send_zero);
    a.set_with_delay(SetDestination::PINS, 0b10, 9); // [5] send_zero: 10 cyc
    a.bind(&mut emit_null);
    a.set_with_delay(SetDestination::PINS, 0b00, 6); // [6] emit_null: 7 cyc
    a.jmp(JmpCondition::OutputShiftRegisterNotEmpty, &mut bit_loop); // [7] jmp !osre, bit_loop (total null = 7+1+1+1 = 10 cyc)
    a.set(SetDestination::Y, 15); // [8] send_gap: set y, 15
    a.bind(&mut gap_loop);
    a.jmp_with_delay(JmpCondition::YDecNonZero, &mut gap_loop, 4); // [9] gap_loop: 16 * 5 = 80 cyc
    a.bind(&mut wrap_source);

    let prog = a.assemble_with_wrap(wrap_source, wrap_target);
    debug_assert_eq!(prog.code.len(), 10);
    prog
}

/// ARINC 429 差分双引脚极性采样与自愈间隙接收状态机程序 (严格占用 22 条指令，运行于 1 bit = 20 PIO 周期)
///
/// 特性：
/// 1. 20 周期/bit 架构 (100k -> 2 MHz, 12.5k -> 250 kHz): 脉冲窗口 10 周期，二次采样落在第 3..6 周期中段；
/// 2. 字间 Gap 与字内断帧超时合一: 3.4-bit 低电平窗口 (`gap_or_next_bit`, 4 cyc/iter * 17 = 68 cyc)；
/// 3. `0b11` 双线同高故障硬件拦截: `verify_pulse` 校验 `y != 0b11`，命中 `0b11` 立即跳至 `clear_and_wait_null` 清空 ISR 并挂起至线缆归零，绝不移入垃圾位。
pub(crate) fn arinc429_rx_program() -> Program<32> {
    let mut a = Assembler::<32>::new();
    let mut reset_gap = a.label();
    let mut gap_or_next_bit = a.label();
    let mut wait_first_bit = a.label();
    let mut verify_pulse = a.label();
    let mut valid_bit = a.label();
    let mut wrap_target = a.label();
    let mut wrap_source = a.label();
    let mut clear_and_wait_null = a.label();

    a.bind(&mut reset_gap);
    a.set(SetDestination::X, 16); // [0] reset_gap
    a.bind(&mut gap_or_next_bit);
    a.mov(MovDestination::OSR, MovOperation::None, MovSource::PINS); // [1]
    a.out(OutDestination::Y, 2); // [2]
    a.jmp(JmpCondition::YDecNonZero, &mut verify_pulse); // [3]
    a.jmp(JmpCondition::XDecNonZero, &mut gap_or_next_bit); // [4] count_null
    a.mov(MovDestination::ISR, MovOperation::None, MovSource::NULL); // [5] sync_ready
    a.bind(&mut wait_first_bit);
    a.mov(MovDestination::OSR, MovOperation::None, MovSource::PINS); // [6]
    a.out(OutDestination::Y, 2); // [7]
    a.jmp(JmpCondition::YIsZero, &mut wait_first_bit); // [8]
    a.bind(&mut verify_pulse);
    a.mov(MovDestination::OSR, MovOperation::None, MovSource::PINS); // [9]
    a.out(OutDestination::Y, 2); // [10]
    a.jmp(JmpCondition::YIsZero, &mut reset_gap); // [11]
    a.set(SetDestination::X, 3); // [12]
    a.jmp(JmpCondition::XNotEqualY, &mut valid_bit); // [13] 0b01 / 0b10 -> valid_bit
    a.jmp(JmpCondition::Always, &mut clear_and_wait_null); // [14] 0b11 -> clear_and_wait_null
    a.bind(&mut valid_bit);
    a.r#in(InSource::Y, 1); // [15]
    a.set(SetDestination::X, 16); // [16]
    a.bind(&mut wrap_target);
    a.mov(MovDestination::OSR, MovOperation::None, MovSource::PINS); // [17] wait_null
    a.out(OutDestination::Y, 2); // [18]
    a.jmp(JmpCondition::YIsZero, &mut reset_gap); // [19]
    a.jmp(JmpCondition::XDecNonZero, &mut wrap_target); // [20]
    a.bind(&mut clear_and_wait_null);
    a.mov(MovDestination::ISR, MovOperation::None, MovSource::NULL); // [21] clear_and_wait_null
    a.bind(&mut wrap_source);

    let prog = a.assemble_with_wrap(wrap_source, wrap_target);
    debug_assert_eq!(prog.code.len(), 22);
    prog
}
