//! Race countdown clock for Dad, Christmas 2026.
//! Pico 2 W + 4-digit 7-segment display, time from NTP over WiFi.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering};
use cyw43::{JoinOptions, aligned_bytes};
use cyw43_pio::{PioSpi, RM2_CLOCK_DIVIDER};
use defmt::*;
use embassy_executor::Spawner;
use embassy_net::tcp::{TcpListener, TcpSocket};
use embassy_net::udp::UdpSocket;
use embassy_net::wire::IpAddr;
use embassy_net::{StackStorage, StaticPool};
use embassy_rp::adc;
use embassy_rp::clocks::RoscRng;
use embassy_rp::flash::{ERASE_SIZE};
use embassy_rp::gpio::Pull;
use embassy_rp::gpio::{Level, Output};
use embassy_rp::mode::Async;
use embassy_rp::peripherals::USB;
use embassy_rp::peripherals::{DMA_CH0, DMA_CH1, DMA_CH2, PIO0};
use embassy_rp::pio::{InterruptHandler, Pio};
use embassy_rp::usb;
use embassy_rp::usb::Driver;
use embassy_rp::{bind_interrupts, dma};
use embassy_time::{Duration, Timer, WithTimeout};
use embedded_io_async::Write;
use panic_probe as _;
use static_cell::ConstStaticCell;
use static_cell::StaticCell;
use embassy_rp::watchdog::*;

static RACE_DAY: AtomicU32 = AtomicU32::new(8888);
static DAYS: AtomicU32 = AtomicU32::new(8888);
static TODAY: AtomicU32 = AtomicU32::new(8888);
// static TIME: AtomicU32 = AtomicU32::new(8888);

const ADDR_OFFSET: u32 = 0x200000;
const FLASH_SIZE: usize = 4 * 1024 * 1024;

mod secrets;
use secrets::{WIFI_NETWORK, WIFI_PASSWORD};

// Program metadata for `picotool info`.
// This isn't needed, but it's recommended to have these minimal entries.
#[unsafe(link_section = ".bi_entries")]
#[used]
pub static PICOTOOL_ENTRIES: [embassy_rp::binary_info::EntryAddr; 4] = [
    embassy_rp::binary_info::rp_program_name!(c"Race Countdown!"),
    embassy_rp::binary_info::rp_program_description!(c"Counts down days until a race"),
    embassy_rp::binary_info::rp_cargo_version!(),
    embassy_rp::binary_info::rp_program_build_attribute!(),
];

bind_interrupts!(struct Irqs {
    PIO0_IRQ_0 => InterruptHandler<PIO0>;
    DMA_IRQ_0 => dma::InterruptHandler<DMA_CH0>, dma::InterruptHandler<DMA_CH1>, embassy_rp::dma::InterruptHandler<DMA_CH2>;
    USBCTRL_IRQ => usb::InterruptHandler<USB>;
    ADC_IRQ_FIFO => adc::InterruptHandler;
});

#[embassy_executor::task]
async fn cyw43_task(
    runner: cyw43::Runner<
        'static,
        cyw43::SpiBus<Output<'static>, PioSpi<'static, PIO0, 0>>,
        cyw43::Cyw43439,
    >,
) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn logger_task(driver: Driver<'static, USB>) {
    embassy_usb_logger::run!(1024, log::LevelFilter::Info, driver);
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static>) -> ! {
    runner.run().await
}

#[embassy_executor::main(
    executor = "embassy_rp::executor::Executor",
    entry = "cortex_m_rt::entry"
)]
async fn main(spawner: Spawner) {
    let p = embassy_rp::init(Default::default());
    let fw = aligned_bytes!("../../embassy/cyw43-firmware/43439A0.bin");
    let clm = aligned_bytes!("../../embassy/cyw43-firmware/43439A0_clm.bin");
    let nvram = cyw43::nvram_bytes!("../../embassy/cyw43-firmware/nvram_rp2040.txt");
    let pwr = Output::new(p.PIN_23, Level::Low);
    let cs = Output::new(p.PIN_25, Level::High);
    let mut pio = Pio::new(p.PIO0, Irqs);
    let spi = PioSpi::new(
        &mut pio.common,
        pio.sm0,
        RM2_CLOCK_DIVIDER,
        pio.irq0,
        cs,
        p.PIN_24,
        p.PIN_29,
        dma::Channel::new(p.DMA_CH0, Irqs),
        dma::Channel::new(p.DMA_CH1, Irqs),
    );
    static STATE: StaticCell<cyw43::State> = StaticCell::new();
    let state = STATE.init(cyw43::State::new());
    let (_net_device, mut control, runner) = cyw43::new(state, pwr, spi, fw, nvram).await;
    spawner.spawn(unwrap!(cyw43_task(runner)));
    control.init(clm, cyw43::Config::default()).await;
    control
        .set_power_management(cyw43::PowerManagementMode::PowerSave)
        .await;
    let driver = Driver::new(p.USB, Irqs);
    spawner.spawn(logger_task(driver).unwrap());
    // Generate random seed
    let mut rng = RoscRng;
    let seed = rng.next_u64();
    // Init network stack
    static STACK: StaticCell<StackStorage> = StaticCell::new();
    // cyw43 receives each frame with its bus headers straight into these buffers.
    static POOL: ConstStaticCell<StaticPool<{ cyw43::RX_BUF_SIZE }, 16, { cyw43::RX_BUF_ALIGN }>> =
        ConstStaticCell::new(StaticPool::new());
    let (stack, runner) =
        embassy_net::Stack::new(STACK.init(StackStorage::new()), POOL.take(), seed);
    // Add the network interface to the stack.
    static DEVICE: StaticCell<cyw43::NetDriver<'static>> = StaticCell::new();
    let iface = unwrap!(stack.add_iface_borrowed(DEVICE.init(_net_device)));
    unwrap!(iface.set_dhcpv4(Some(Default::default())));
    spawner.spawn(unwrap!(net_task(runner)));
    while let Err(err) = control
        .join(WIFI_NETWORK, JoinOptions::new(WIFI_PASSWORD.as_bytes()))
        .await
    {
        log::info!("\njoin failed: {:?}", err);
    }
    let segs: [Output<'static>; 7] = [
        Output::new(p.PIN_13, Level::Low), // a  top
        Output::new(p.PIN_5, Level::Low),  // b  top right
        Output::new(p.PIN_6, Level::Low),  // c  bottom right
        Output::new(p.PIN_9, Level::Low),  // d  bottom
        Output::new(p.PIN_4, Level::Low),  // e  bottom left
        Output::new(p.PIN_12, Level::Low), // f  top left
        Output::new(p.PIN_10, Level::Low), // g  middle
    ];
    let digits: [Output<'static>; 4] = [
        Output::new(p.PIN_0, Level::High), // digit 1
        Output::new(p.PIN_2, Level::High), // digit 2
        Output::new(p.PIN_3, Level::High), // digit 3
        Output::new(p.PIN_1, Level::High), //digit 4
    ];
    let adc = adc::Adc::new(p.ADC, Irqs, adc::Config::default());
    let pot = adc::Channel::new_pin(p.PIN_26, Pull::None);
    let leds: [Output<'static>; 3] = [
        Output::new(p.PIN_16, Level::Low), // red
        Output::new(p.PIN_17, Level::Low), // orange
        Output::new(p.PIN_18, Level::Low), // green
    ];
    spawner.spawn(unwrap!(multiplex(segs, digits, adc, pot)));
    log::info!("\nwaiting for link...");
    iface.wait_link_up().await;
    log::info!("\nwaiting for DHCP...");
    iface.wait_config_up().await;
    log::info!("\nNetwork is running!");
    // let ip = iface.ip_addrs();
    // log::info!("ip: {:?}", ip);
    let mut buf = [0u32; 1];
    let mut flash = embassy_rp::flash::Flash::<Async, FLASH_SIZE>::new(p.FLASH, p.DMA_CH2, Irqs);
    defmt::unwrap!(flash.background_read(ADDR_OFFSET, &mut buf)).await;
    let day = buf[0];
    RACE_DAY.store(day, Ordering::Relaxed);
    log::info!("\nday read = {day}");
    spawner.spawn(unwrap!(time(stack, leds)));
    spawner.spawn(unwrap!(serve_webpage(stack, flash)));
    let mut watchdog = Watchdog::new(p.WATCHDOG);
    watchdog.start(Duration::from_secs(5));
    loop {
        watchdog.feed(Duration::from_secs(5));
        Timer::after(Duration::from_secs(2)).await;
    }
}

const DIGIT_SEGMENTS: [u8; 10] = [
    0b0111111, // 0
    0b0000110, // 1
    0b1011011, // 2
    0b1001111, // 3
    0b1100110, // 4
    0b1101101, // 5
    0b1111101, // 6
    0b0000111, // 7
    0b1111111, // 8
    0b1101111, // 9
];

#[embassy_executor::task]
async fn multiplex(
    mut segs: [Output<'static>; 7],
    mut digits: [Output<'static>; 4],
    mut adc: adc::Adc<'static, embassy_rp::mode::Async>,
    mut pot: adc::Channel<'static>,
) {
    loop {
        // split into respective digits
        let mut val: u32 = DAYS.load(Ordering::Relaxed);
        if val > 9999 {
            val = 9999;
        };
        let d1 = (val / 1000) % 10;
        let d1b = DIGIT_SEGMENTS[d1 as usize];
        let d2 = (val / 100) % 10;
        let d2b = DIGIT_SEGMENTS[d2 as usize];
        let d3 = (val / 10) % 10;
        let d3b = DIGIT_SEGMENTS[d3 as usize];
        let d4 = (val / 1) % 10;
        let d4b = DIGIT_SEGMENTS[d4 as usize];
        let d: [u8; 4] = [d1b, d2b, d3b, d4b];
        for b in 0..4 {
            digits[b].set_drive_strength(embassy_rp::gpio::Drive::_12mA);
        }
        for a in 0..4 {
            // digit 1
            digits[a].set_low();
            for i in 0..7 {
                let on = (d[a] >> i) & 1;
                if on == 1 {
                    segs[i].set_high();
                } else {
                    segs[i].set_low();
                }
            }
            let level = adc.read(&mut pot).await.unwrap();
            let delay = Duration::from_micros((level / 2) as u64);
            Timer::after(delay).await;
            digits[a].set_high();
            let remain = Duration::from_micros(2047 - (level / 2) as u64);
            Timer::after(remain).await;
        }
    }
}

#[embassy_executor::task]
async fn time(stack: embassy_net::Stack<'static>, mut leds: [Output<'static>; 3]) {
    loop {
        let mut socket = UdpSocket::new(stack).unwrap();
        socket.bind(19122u16, 0u16).unwrap();
        let mut request = [0u8; 48];
        request[0] = 0x1B;
        let server = (IpAddr::v4(216, 239, 35, 0), 123u16);
        match socket.send_slice(&request, server).await {
            Ok(_) => {
                let result = socket.recv().with_timeout(Duration::from_secs(10)).await;
                match result {
                    Ok(Ok((reply, _meta))) => {
                        let secs = u32::from_be_bytes([reply[40], reply[41], reply[42], reply[43]]);
                        let unix = secs as u64 - 2_208_988_800;
                        let local_secs = unix + 28800;
                        let secs_into_day = local_secs % 86_400;
                        // spawner.spawn(unwrap!(track_time(secs_into_day)));
                        let days = local_secs / 86400;
                        TODAY.store(days as u32, Ordering::Relaxed);
                        let race_day = RACE_DAY.load(Ordering::Relaxed);
                        let days_until_race = race_day.saturating_sub(days as u32);
                        DAYS.store(days_until_race as u32, Ordering::Relaxed);
                        let secs_until_midnight = 86_400 - secs_into_day;
                        if days_until_race < 14 {
                            leds[0].set_high();
                            leds[1].set_low();
                            leds[2].set_low();
                        } else if days_until_race < 30 {
                            leds[1].set_high();
                            leds[2].set_low();
                            leds[0].set_low();
                        } else {
                            leds[2].set_high();
                            leds[1].set_low();
                            leds[0].set_low();
                        }
                        Timer::after_secs(secs_until_midnight).await;
                    }
                    Ok(Err(e)) => {
                        log::info!("receive error: {:?}", e);
                        Timer::after_secs(5).await;
                    }
                    Err(_) => {
                        log::info!("Time request timed out!");
                        Timer::after_secs(5).await;
                    }
                }
            }
            Err(e) => {
                log::warn!("Failed to send UdpSocket! {:?}", e);
                Timer::after_secs(5).await
            }
        }
    }
}

#[embassy_executor::task]
async fn serve_webpage(
    stack: embassy_net::Stack<'static>,
    mut flash: embassy_rp::flash::Flash<'static, Async, FLASH_SIZE>,
) {
    let mut rx_buffer = [0; 4096];
    let mut tx_buffer = [0; 4096];
    let mut buf = [0; 4096];
    let mut listener = unwrap!(TcpListener::new(stack));
    unwrap!(listener.listen(80));
    loop {
        log::info!("Listening on TCP:80...");
        let token = match listener.accept().await {
            Ok(token) => token,
            Err(e) => {
                log::warn!("accept error: {:?}", e);
                continue;
            }
        };
        let mut socket = unwrap!(TcpSocket::new(stack, &mut rx_buffer, &mut tx_buffer));
        socket.set_timeout(Some(Duration::from_secs(10)));
        if let Err(e) = socket.accept(token).await {
            log::warn!("accept error: {:?}", e);
            continue;
        }
        log::info!("Received connection from {:?}", socket.remote_addr());
        loop {
            let _n = match socket.read(&mut buf).await {
                Ok(0) => {
                    log::warn!("read EOF");
                    break;
                }
                Ok(n) => match str::from_utf8(&buf[..n]) {
                    Ok(s) => {
                        log::info!("\n{s}\n");
                        if let Some((_, after_start)) = s.split_once("date=") {
                            if let Some((middle, _)) = after_start.split_once("\n") {
                                if let Some((split, _)) = middle.split_once(" HTTP/1.1") {
                                    log::info!("{}", split);
                                    let mut iterator = split.split("-");
                                    match iterator.next() {
                                        Some(day) => match iterator.next() {
                                            Some(month) => match iterator.next() {
                                                Some(year) => {
                                                    let race_day = days_from_civil(
                                                        year.parse::<i64>().unwrap(),
                                                        month.parse().unwrap(),
                                                        day.parse().unwrap(),
                                                    );
                                                    log::info!("days_until = {race_day}");
                                                    let days_until_race = race_day
                                                        - TODAY.load(Ordering::Relaxed) as i64;
                                                    if days_until_race < 0 {
                                                        let days_until_race = 0;
                                                        DAYS.store(
                                                            days_until_race as u32,
                                                            Ordering::Relaxed,
                                                        );
                                                        log::info!(
                                                            "days_until_race = {days_until_race}"
                                                        );
                                                        log::info!(
                                                            "TODAY (atomic) = {}",
                                                            TODAY.load(Ordering::Relaxed)
                                                        );
                                                        let race_day = race_day as u32;
                                                        defmt::unwrap!(flash.blocking_erase(
                                                            ADDR_OFFSET,
                                                            ADDR_OFFSET + ERASE_SIZE as u32
                                                        ));
                                                        defmt::unwrap!(flash.blocking_write(
                                                            ADDR_OFFSET,
                                                            &race_day.to_le_bytes()
                                                        ));
                                                        RACE_DAY.store(race_day, Ordering::Relaxed);
                                                    } else {
                                                        DAYS.store(
                                                            days_until_race as u32,
                                                            Ordering::Relaxed,
                                                        );
                                                        log::info!(
                                                            "days_until_race = {days_until_race}"
                                                        );
                                                        log::info!(
                                                            "TODAY (atomic) = {}",
                                                            TODAY.load(Ordering::Relaxed)
                                                        );
                                                        let race_day = race_day as u32;
                                                        defmt::unwrap!(flash.blocking_erase(
                                                            ADDR_OFFSET,
                                                            ADDR_OFFSET + ERASE_SIZE as u32
                                                        ));
                                                        defmt::unwrap!(flash.blocking_write(
                                                            ADDR_OFFSET,
                                                            &race_day.to_le_bytes()
                                                        ));
                                                        RACE_DAY.store(race_day, Ordering::Relaxed);
                                                    }
                                                }
                                                None => {
                                                    log::warn!("No day provided!");
                                                    break;
                                                }
                                            },
                                            None => {
                                                log::warn!("No day provided!");
                                                break;
                                            }
                                        },
                                        None => {
                                            log::warn!("No day provided!");
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("write error: {:?}", e);
                    }
                },
                Err(e) => {
                    log::warn!("read error: {:?}", e);
                    break;
                }
            };
            let header_buffer =
                b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n";
            let html_file = include_str!("../web/index.html");
            let html_pre_days = html_file.split_once("{DAYS}");
            match html_pre_days {
                Some(_) => {
                    let mut html_days = DAYS.load(Ordering::Relaxed);
                    if html_days > 9999 {
                        html_days = 0;
                    }
                    let html_chunk_a = html_pre_days.map(|t| t.0).unwrap_or("error").as_bytes();
                    let mut itoa_buffer = itoa::Buffer::new();
                    let html_chunk_b = itoa_buffer.format(html_days as u32).as_bytes();
                    let html_chunk_c = html_pre_days.map(|t| t.1).unwrap_or("error").as_bytes();
                    match socket.write_all(header_buffer).await {
                        Ok(()) => {}
                        Err(e) => {
                            log::warn!("write error: {:?}", e);
                            break;
                        }
                    }
                    match socket.write_all(html_chunk_a).await {
                        Ok(()) => {}
                        Err(e) => {
                            log::warn!("write error: {:?}", e);
                            break;
                        }
                    }
                    match socket.write_all(html_chunk_b).await {
                        Ok(()) => {}
                        Err(e) => {
                            log::warn!("write error: {:?}", e);
                            break;
                        }
                    }
                    match socket.write_all(html_chunk_c).await {
                        Ok(()) => {}
                        Err(e) => {
                            log::warn!("write error: {:?}", e);
                            break;
                        }
                    }
                    match socket.flush().await {
                        Ok(()) => socket.close(),
                        Err(e) => {
                            log::warn!("write error: {:?}", e);
                            break;
                        }
                    }
                }
                None => {
                    break;
                }
            }
        }
    }
}

pub const fn days_from_civil(mut y: i64, m: u32, d: u32) -> i64 {
    y -= (m <= 2) as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy as u64; // [0, 146096]
    era * 146_097 + (doe as i64) - 719_468
}

// #[embassy_executor::task]
// async fn track_time(secs_into_day: u64) {
//     let hours = secs_into_day /  3600;
//     let minutes = secs_into_day /  60;
//     let time = (hours * 100) + minutes;
//     log::info!("Time: {time}");
//     loop {
//         TIME.store(time as u32, Ordering::Relaxed);
//         Timer::after_secs(1).await;
//     }
// }