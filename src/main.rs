#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod address_book;
mod audio;
mod capture;
mod direct;
mod direct_media;
mod direct_sdp;
mod display_modes;
mod host;
mod input;
mod ip_access;
mod metrics;
mod player;
mod port_mapping;
mod preview;
#[cfg(all(feature = "qa", target_os = "macos"))]
mod qa;
mod resolution;
mod rtc;
mod session;
mod ui;
mod video_codec;
mod video_repair;
mod z1;

fn app_icon() -> eframe::egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/zet.png"))
        .expect("bundled Zet icon")
}

fn main() -> eframe::Result {
    #[cfg(not(target_os = "macos"))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--play-window")) {
        player::game_main();
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Zet network runtime");
    let _entered = runtime.enter();
    let opts = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_app_id("io.nuvion.play")
            .with_icon(app_icon())
            .with_inner_size([1000.0, 680.0])
            .with_min_inner_size([500.0, 470.0]),
        ..Default::default()
    };
    let modes = display_modes::SharedModes::default();
    let result = display_modes::run(
        opts,
        modes.clone(),
        Box::new(move |cc| {
            cc.egui_ctx
                .send_viewport_cmd(eframe::egui::ViewportCommand::SetTheme(
                    eframe::egui::SystemTheme::Dark,
                ));
            #[cfg(all(feature = "qa", target_os = "macos"))]
            qa::start_if_requested(&cc.egui_ctx);
            Ok(Box::new(ui::Launcher::new(&cc.egui_ctx, modes)))
        }),
    );
    drop(_entered);
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    result
}
