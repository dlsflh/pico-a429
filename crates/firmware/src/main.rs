#![no_std]
#![no_main]

#[cfg(feature = "debug-rtt")]
use defmt_rtt as _;
#[cfg(feature = "debug-rtt")]
use panic_probe as _;

#[cfg(not(feature = "debug-rtt"))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    cortex_m::interrupt::disable();
    loop {
        cortex_m::asm::wfi();
    }
}

mod channel;
mod driver;
mod pio_programs;
mod usb_service;

use embassy_executor::Spawner;
use embassy_rp::bind_interrupts;
use embassy_rp::gpio::{Level, Output};
use embassy_rp::peripherals::{PIO0, PIO1, PIO2, USB};
use embassy_rp::pio::{LoadedProgram, Pio};
use embassy_rp::usb::Driver;
use embassy_usb::Builder;
use embassy_usb::class::cdc_acm::{CdcAcmClass, State};

use arinc429_core::baud::ArincSpeed;

use crate::channel::{ChannelDirection, CyclicTable};
use crate::driver::ChannelDevice;
use crate::driver::device::PioIrq1Handler;
use crate::usb_service::{cmd_dispatch_task, usb_cdc_rx_task, usb_cdc_tx_task, usb_task};

bind_interrupts!(struct Irqs {
    USBCTRL_IRQ => embassy_rp::usb::InterruptHandler<USB>;
    PIO0_IRQ_0 => embassy_rp::pio::InterruptHandler<PIO0>;
    PIO0_IRQ_1 => PioIrq1Handler<0>;
    PIO1_IRQ_0 => embassy_rp::pio::InterruptHandler<PIO1>;
    PIO1_IRQ_1 => PioIrq1Handler<1>;
    PIO2_IRQ_0 => embassy_rp::pio::InterruptHandler<PIO2>;
    PIO2_IRQ_1 => PioIrq1Handler<2>;
});

macro_rules! define_channel_task {
    ($fn_name:ident, $pio:ident, $sm:literal) => {
        #[embassy_executor::task]
        async fn $fn_name(mut dev: ChannelDevice<'static, $pio, $sm>) {
            dev.run().await;
        }
    };
}

define_channel_task!(channel_0_task, PIO0, 0);
define_channel_task!(channel_1_task, PIO0, 1);
define_channel_task!(channel_2_task, PIO0, 2);
define_channel_task!(channel_3_task, PIO0, 3);
define_channel_task!(channel_4_task, PIO1, 0);
define_channel_task!(channel_5_task, PIO1, 1);
define_channel_task!(channel_6_task, PIO1, 2);
define_channel_task!(channel_7_task, PIO1, 3);
define_channel_task!(channel_8_task, PIO2, 0);
define_channel_task!(channel_9_task, PIO2, 1);
define_channel_task!(channel_10_task, PIO2, 2);
define_channel_task!(channel_11_task, PIO2, 3);

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_rp::init(Default::default());

    // 0. 硬件安全隔离保护
    // 保护 Pico 2 W 内部总线：PIN_25 为 CYW43439 SPI_CS (低电平有效)，强制置为 High 消除未预期片选与寄生漏电
    let _cs = Output::new(p.PIN_25, Level::High);
    core::mem::forget(_cs); // 永久维持 High 电平，防止局部析构重置引脚状态

    // 1. 初始化 USB CDC ACM 虚拟串口
    let driver = Driver::new(p.USB, Irqs);
    let mut config = embassy_usb::Config::new(0x2E8A, 0x000A); // Raspberry Pi Pico CDC
    config.manufacturer = Some("Raspberry Pi / ARINC-429");
    config.product = Some("Pico-429 12CH Adapter");
    config.serial_number = Some("429-012");
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    static CONFIG_DESCRIPTOR: static_cell::StaticCell<[u8; 256]> = static_cell::StaticCell::new();
    static BOS_DESCRIPTOR: static_cell::StaticCell<[u8; 256]> = static_cell::StaticCell::new();
    static CONTROL_BUF: static_cell::StaticCell<[u8; 64]> = static_cell::StaticCell::new();
    static STATE: static_cell::StaticCell<State> = static_cell::StaticCell::new();

    let mut builder = Builder::new(
        driver,
        config,
        CONFIG_DESCRIPTOR.init([0; 256]),
        BOS_DESCRIPTOR.init([0; 256]),
        &mut [],
        CONTROL_BUF.init([0; 64]),
    );

    let state = STATE.init(State::new());
    let cdc_class = CdcAcmClass::new(&mut builder, state, 64);
    let (sender, receiver, control) = cdc_class.split_with_control();
    let usb = builder.build();

    spawner.spawn(usb_task(usb).unwrap());
    spawner.spawn(usb_cdc_rx_task(receiver).unwrap());
    spawner.spawn(cmd_dispatch_task().unwrap());
    spawner.spawn(usb_cdc_tx_task(sender, control).unwrap());

    // 2. 初始化 3 个硬件 PIO 模块 (PIO0, PIO1, PIO2 对应 12 个物理通道)
    // 每个 PIO 仅装载一次 TX (10字) 与 RX (22字) 微代码 (32/32字常驻)
    {
        use embassy_rp::interrupt::typelevel::Interrupt;
        embassy_rp::interrupt::typelevel::PIO0_IRQ_1::unpend();
        embassy_rp::interrupt::typelevel::PIO1_IRQ_1::unpend();
        embassy_rp::interrupt::typelevel::PIO2_IRQ_1::unpend();
        unsafe {
            embassy_rp::interrupt::typelevel::PIO0_IRQ_1::enable();
            embassy_rp::interrupt::typelevel::PIO1_IRQ_1::enable();
            embassy_rp::interrupt::typelevel::PIO2_IRQ_1::enable();
        }
    }
    let Pio {
        common: mut c0,
        sm0: sm0_0,
        sm1: sm0_1,
        sm2: sm0_2,
        sm3: sm0_3,
        ..
    } = Pio::new(p.PIO0, Irqs);

    let Pio {
        common: mut c1,
        sm0: sm1_0,
        sm1: sm1_1,
        sm2: sm1_2,
        sm3: sm1_3,
        ..
    } = Pio::new(p.PIO1, Irqs);

    let Pio {
        common: mut c2,
        sm0: sm2_0,
        sm1: sm2_1,
        sm2: sm2_2,
        sm3: sm2_3,
        ..
    } = Pio::new(p.PIO2, Irqs);

    let tx_prog = pio_programs::arinc429_tx_program();
    let rx_prog = pio_programs::arinc429_rx_program();

    static TX_0: static_cell::StaticCell<LoadedProgram<'static, PIO0>> =
        static_cell::StaticCell::new();
    static RX_0: static_cell::StaticCell<LoadedProgram<'static, PIO0>> =
        static_cell::StaticCell::new();
    static TX_1: static_cell::StaticCell<LoadedProgram<'static, PIO1>> =
        static_cell::StaticCell::new();
    static RX_1: static_cell::StaticCell<LoadedProgram<'static, PIO1>> =
        static_cell::StaticCell::new();
    static TX_2: static_cell::StaticCell<LoadedProgram<'static, PIO2>> =
        static_cell::StaticCell::new();
    static RX_2: static_cell::StaticCell<LoadedProgram<'static, PIO2>> =
        static_cell::StaticCell::new();

    let tx_0 = TX_0.init(c0.load_program(&tx_prog));
    let rx_0 = RX_0.init(c0.load_program(&rx_prog));
    let tx_1 = TX_1.init(c1.load_program(&tx_prog));
    let rx_1 = RX_1.init(c1.load_program(&rx_prog));
    let tx_2 = TX_2.init(c2.load_program(&tx_prog));
    let rx_2 = RX_2.init(c2.load_program(&rx_prog));

    macro_rules! spawn_channels {
        ($spawner:expr, $common:expr, $tx_prog:expr, $rx_prog:expr, [
            $(($task:ident, $ch:expr, $sm:expr, $pin_a:expr, $pin_b:expr)),* $(,)?
        ]) => {
            $(
                let cyclic_table = {
                    static CYCLIC_TABLE: static_cell::ConstStaticCell<CyclicTable> =
                        static_cell::ConstStaticCell::new(CyclicTable::new());
                    CYCLIC_TABLE.take()
                };
                let dev = ChannelDevice::new(
                    $ch,
                    &mut $common,
                    $sm,
                    $pin_a,
                    $pin_b,
                    $tx_prog,
                    $rx_prog,
                    ChannelDirection::Disabled,
                    ArincSpeed::High100k,
                    cyclic_table,
                );
                $spawner.spawn($task(dev).unwrap());
            )*
        };
    }

    // 出厂默认基态：全部 12 通道处于 Disabled 静默状态，PIO 状态机停用，引脚高阻弱下拉
    spawn_channels!(
        spawner,
        c0,
        tx_0,
        rx_0,
        [
            (channel_0_task, 0, sm0_0, p.PIN_0, p.PIN_1),
            (channel_1_task, 1, sm0_1, p.PIN_2, p.PIN_3),
            (channel_2_task, 2, sm0_2, p.PIN_4, p.PIN_5),
            (channel_3_task, 3, sm0_3, p.PIN_6, p.PIN_7),
        ]
    );

    spawn_channels!(
        spawner,
        c1,
        tx_1,
        rx_1,
        [
            (channel_4_task, 4, sm1_0, p.PIN_8, p.PIN_9),
            (channel_5_task, 5, sm1_1, p.PIN_10, p.PIN_11),
            (channel_6_task, 6, sm1_2, p.PIN_12, p.PIN_13),
            (channel_7_task, 7, sm1_3, p.PIN_14, p.PIN_15),
        ]
    );

    spawn_channels!(
        spawner,
        c2,
        tx_2,
        rx_2,
        [
            (channel_8_task, 8, sm2_0, p.PIN_16, p.PIN_17),
            (channel_9_task, 9, sm2_1, p.PIN_18, p.PIN_19),
            (channel_10_task, 10, sm2_2, p.PIN_20, p.PIN_21),
            (channel_11_task, 11, sm2_3, p.PIN_26, p.PIN_27),
        ]
    );

    // 保持 main 任务挂起，防止 common 等硬件资源被析构或释放
    core::future::pending::<()>().await;
}
