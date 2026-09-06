// Pure modules — build on every target so `cargo test --target <host>`
// can exercise them without an ESP toolchain.
mod display;
mod font;
mod font_7seg;
mod framebuf;

// Firmware modules — pull in `esp-idf-svc`, so they only exist on the ESP
// target. Host builds stop here; host `main()` is a stub.
#[cfg(target_os = "espidf")]
mod config;
#[cfg(target_os = "espidf")]
mod engine;
#[cfg(target_os = "espidf")]
mod network;
#[cfg(target_os = "espidf")]
mod ota;
#[cfg(target_os = "espidf")]
mod temp_sensor;
#[cfg(target_os = "espidf")]
mod udp_log;
#[cfg(target_os = "espidf")]
mod widget;
#[cfg(target_os = "espidf")]
mod wifi;

#[cfg(not(target_os = "espidf"))]
fn main() {}

#[cfg(target_os = "espidf")]
use esp_idf_svc::eventloop::EspSystemEventLoop;
#[cfg(target_os = "espidf")]
use esp_idf_svc::hal::peripherals::Peripherals;
#[cfg(target_os = "espidf")]
use esp_idf_svc::nvs::EspDefaultNvsPartition;
#[cfg(target_os = "espidf")]
use std::sync::{Arc, Mutex};
#[cfg(target_os = "espidf")]
use std::time::Duration;

#[cfg(target_os = "espidf")]
fn main() {
    // Initialize ESP-IDF logging and system services
    esp_idf_svc::sys::link_patches();
    udp_log::init();

    log::info!("LED Kurokku ESP starting up...");

    let peripherals = Peripherals::take().unwrap();
    let sysloop = EspSystemEventLoop::take().unwrap();
    let nvs_partition = EspDefaultNvsPartition::take().unwrap();

    // Load config from NVS. Provisioned via tools/provision.py.
    // Clone the partition handle — NVS partition is shared, WiFi needs one too
    let nvs = config::open_nvs(nvs_partition.clone()).expect("Failed to open NVS");
    let cfg = config::AppConfig::load(&nvs);
    drop(nvs); // release the NVS handle before WiFi needs the partition

    // Apply the configured log level now that NVS is loaded. Until this point
    // we run at the logger's default level so startup/config logs are visible.
    log::set_max_level(config::parse_level(&cfg.log_level));

    #[cfg(feature = "max7219")]
    {
        use display::{AnyDisplay, Display};

        let mut disp = display::max7219::Max7219::new(
            peripherals.spi2,
            peripherals.pins.gpio6,  // SCLK
            peripherals.pins.gpio7,  // MOSI
            peripherals.pins.gpio10, // CS
        )
        .expect("Failed to create MAX7219");

        disp.init().expect("Failed to init MAX7219");
        disp.set_brightness(cfg.default_brightness);
        log::info!("MAX7219 initialized");

        let any_disp = AnyDisplay::Pixel(Box::new(disp));
        run(cfg, any_disp, "max7219", peripherals.modem, sysloop, nvs_partition);
    }

    #[cfg(feature = "tm1637")]
    {
        use display::{AnyDisplay, Display};

        let mut disp = display::tm1637::Tm1637::new(
            peripherals.pins.gpio4, // CLK
            peripherals.pins.gpio5, // DIO
        )
        .expect("Failed to create TM1637");

        disp.init().expect("Failed to init TM1637");
        disp.set_brightness(cfg.default_brightness);
        log::info!("TM1637 initialized");

        let any_disp = AnyDisplay::Segment(Box::new(disp));
        run(cfg, any_disp, "tm1637", peripherals.modem, sysloop, nvs_partition);
    }

    #[cfg(not(any(feature = "max7219", feature = "tm1637")))]
    {
        log::error!(
            "No display feature enabled! Build with --features max7219 or --features tm1637"
        );
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// How many times to attempt the initial association before giving up and
/// letting the engine start offline. A busy AP or a slow DHCP server routinely
/// loses the first attempt; one failure shouldn't cost a reboot cycle.
///
/// Deliberately only two. A failed `connect()` costs ~19s (measured:
/// `ESP_ERR_TIMEOUT` from `BlockingWifi`'s internal timeout), and every second
/// of that is dead time before the clock appears. The expensive failure — the
/// SSID isn't there at all — is also the one where retrying is useless, since
/// attempts 2 and 3 time out identically. Transient failures that a retry
/// actually fixes tend to fail fast. Two attempts buys the useful case without
/// making the hopeless case take a full minute.
#[cfg(all(target_os = "espidf", any(feature = "max7219", feature = "tm1637")))]
const JOIN_ATTEMPTS: u32 = 2;

/// Backoff between boot-time join attempts.
#[cfg(all(target_os = "espidf", any(feature = "max7219", feature = "tm1637")))]
const JOIN_RETRY_DELAY: Duration = Duration::from_secs(2);

/// How long to wait for the first NTP sync when the station is associated.
#[cfg(all(target_os = "espidf", any(feature = "max7219", feature = "tm1637")))]
const NTP_FIRST_SYNC_WAIT: Duration = Duration::from_secs(15);

/// Try to associate a few times, returning whether we got a link. Failure is
/// not fatal: the caller keeps the driver so the engine's reconnect path can
/// carry on trying.
#[cfg(all(target_os = "espidf", any(feature = "max7219", feature = "tm1637")))]
fn join_with_retries(
    wifi: &mut esp_idf_svc::wifi::BlockingWifi<esp_idf_svc::wifi::EspWifi<'static>>,
) -> bool {
    for attempt in 1..=JOIN_ATTEMPTS {
        match wifi::join(wifi) {
            Ok(()) => return true,
            Err(e) => {
                log::warn!("WiFi join attempt {}/{} failed: {}", attempt, JOIN_ATTEMPTS, e);
                if attempt < JOIN_ATTEMPTS {
                    std::thread::sleep(JOIN_RETRY_DELAY);
                }
            }
        }
    }
    false
}

/// Shared post-display startup: show banner, connect WiFi, sync NTP, run engine.
/// Diverges after display initialization so both backends reuse this path.
#[cfg(all(target_os = "espidf", any(feature = "max7219", feature = "tm1637")))]
fn run(
    cfg: config::AppConfig,
    mut any_disp: display::AnyDisplay,
    display_type: &'static str,
    modem: esp_idf_svc::hal::modem::Modem,
    sysloop: EspSystemEventLoop,
    nvs_partition: EspDefaultNvsPartition,
) -> ! {
    use widget::{CancelToken, Widget};

    // Keep a partition handle for the engine so remote config updates can be
    // persisted. wifi::init consumes the original below.
    let engine_nvs = nvs_partition.clone();

    // Apply the timezone before anything else can read the clock. This used to
    // happen only after a successful NTP sync, which left a device with no
    // network showing UTC even though its TZ was provisioned.
    if let Err(e) = wifi::set_timezone(&cfg.tz) {
        log::warn!("Timezone set failed: {}", e);
    }

    // Log the station MAC unconditionally, before any join attempt. On a
    // network that authenticates by registered MAC you need this value
    // *before* the device is allowed to associate, so it can't be something
    // we only print once we're online.
    match wifi::sta_mac() {
        Ok(mac) => log::info!("Station MAC: {}", mac),
        Err(e) => log::warn!("Could not read station MAC: {}", e),
    }

    match ota::running_partition_info() {
        Ok(info) => log::info!("Firmware: {}", info),
        Err(e) => log::warn!("Could not read OTA info: {}", e),
    }

    // Show startup banner. Widgets that don't yet support the active display
    // type silently return Err — that's fine here; we ignore it.
    {
        let banner = if matches!(any_disp, display::AnyDisplay::Pixel(_)) {
            "LED クロック"
        } else {
            "KUROKKU"
        };
        let cancel = CancelToken::with_timeout(Duration::from_secs(3));
        let mut status = widget::status::Status::new(banner, Duration::from_secs(3));
        let _ = status.run(&mut any_disp, &cancel);
    }

    if !cfg.has_wifi_config() {
        log::warn!("No WiFi credentials configured");
        let cancel = CancelToken::with_timeout(Duration::from_secs(3));
        let mut status = widget::status::Status::new("NO CFG", Duration::from_secs(3));
        let _ = status.run(&mut any_disp, &cancel);
    }

    // The SNTP handle must outlive the engine: dropping it calls sntp_stop()
    // and kills periodic re-sync, which strands the device on whatever time it
    // had at boot. Held at function scope so it lives as long as eng.run()
    // (which never returns). See issue #11.
    let mut _sntp: Option<wifi::EspSntp> = None;

    let wifi_handle: Option<engine::SharedWifi> = if cfg.has_wifi_config() {
        match wifi::init(&cfg.wifi_ssid, &cfg.wifi_password, modem, sysloop, nvs_partition) {
            Ok(mut w) => {
                // Paint a marker before associating. Each failed attempt costs
                // ~19s inside esp-idf, and the display thread doesn't exist
                // yet, so without this the panel sits on the last banner frame
                // for the whole join and looks hung. Duration::ZERO makes
                // Status blit once and return rather than blocking.
                {
                    let cancel = CancelToken::new();
                    let mut status = widget::status::Status::new("WIFI", Duration::ZERO);
                    let _ = status.run(&mut any_disp, &cancel);
                }

                let joined = join_with_retries(&mut w);

                if joined {
                    let ip = wifi::get_ip(&w).unwrap_or_else(|| "?.?.?.?".to_string());
                    log::info!("Connected: {}", ip);
                    let cancel = CancelToken::with_timeout(Duration::from_secs(3));
                    let mut status = widget::status::Status::new(&ip, Duration::from_secs(3));
                    let _ = status.run(&mut any_disp, &cancel);

                    if let Some(ref host) = cfg.syslog_host {
                        udp_log::enable_udp(host, &cfg.device_id);
                    }
                } else {
                    log::warn!("WiFi join failed; starting engine offline");
                    let cancel = CancelToken::with_timeout(Duration::from_secs(3));
                    let mut status = widget::status::Status::new("NO WIFI", Duration::from_secs(3));
                    let _ = status.run(&mut any_disp, &cancel);
                }

                // Start SNTP either way. The handle is stored at function scope
                // so periodic re-sync keeps running for the life of the engine
                // (#11) — and starting it even without a link means a device
                // that associates later, via the network thread's reconnect,
                // still gets the right time without a reboot. Only wait for the
                // first sync when there's actually a link to wait on.
                let first_sync_wait = if joined { NTP_FIRST_SYNC_WAIT } else { Duration::ZERO };
                _sntp = match wifi::sync_ntp(cfg.ntp_server.as_deref(), first_sync_wait) {
                    Ok(sntp) => Some(sntp),
                    Err(e) => {
                        log::warn!("NTP sync failed: {}", e);
                        None
                    }
                };

                // Hand the driver to the engine even when the join failed. The
                // network thread's reconnect path can then keep retrying in
                // place, instead of the device sitting dead until the
                // consecutive-failure reboot kicks in and starts over. This is
                // also the seam a setup portal would take over at.
                Some(Arc::new(Mutex::new(w)))
            }
            Err(e) => {
                // Driver creation failed, so there is no handle to retry with.
                log::error!("WiFi unavailable: {}", e);
                let cancel = CancelToken::with_timeout(Duration::from_secs(3));
                let mut status = widget::status::Status::new("NO WIFI", Duration::from_secs(3));
                let _ = status.run(&mut any_disp, &cancel);
                None
            }
        }
    } else {
        None
    };

    let source: Box<dyn network::InstructionSource> = Box::new(
        network::polling::HttpPoller::new(
            &cfg.server_url,
            &cfg.device_id,
            display_type,
            Duration::from_millis(cfg.poll_interval_ms),
        ),
    );

    let eng = engine::Engine::new(cfg, engine_nvs);
    log::info!("Starting engine");
    eng.run(any_disp, source, wifi_handle);
}
