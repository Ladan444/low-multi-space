mod app;
mod config;
mod core;
mod fonts;
mod onboarding;
mod onboarding_ui;
mod theme;
#[cfg(all(windows, target_arch = "x86_64", target_env = "msvc"))]
mod updater;

fn main() -> eframe::Result {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,wgpu_core=warn,wgpu_hal=warn,naga=warn"),
    )
    .init();

    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("assets/icon.png");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1680.0, 1020.0])
            .with_min_inner_size([1120.0, 720.0])
            .with_icon(icon)
            .with_title("LOW-MULTI-SPACE"),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: eframe::WgpuConfiguration::default().with_surface_config(
            eframe::SurfaceConfig {
                present_mode: eframe::wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: Some(2),
            },
        ),
        ..Default::default()
    };

    eframe::run_native(
        "LOW-MULTI-SPACE",
        options,
        Box::new(|cc| Ok(Box::new(app::LmsApp::new(cc)))),
    )
}
