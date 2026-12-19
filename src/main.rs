#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod analyze;
mod app;
mod delete;
mod dupes;
mod fmt;
mod model;
mod platform;
mod scan;

use eframe::egui;

fn main() {
    // wgpu (Direct3D 12 / Vulkan) first; OpenGL as a fallback for machines without it.
    if let Err(e) = run(eframe::Renderer::Wgpu) {
        eprintln!("wgpu renderer failed ({e}), trying OpenGL");
        if let Err(e) = run(eframe::Renderer::Glow) {
            eprintln!("could not open a window: {e}");
            std::process::exit(1);
        }
    }
}

fn run(renderer: eframe::Renderer) -> eframe::Result {
    let options = eframe::NativeOptions {
        renderer,
        viewport: egui::ViewportBuilder::default()
            .with_title("DiskTidy")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native(
        "DiskTidy",
        options,
        Box::new(|cc| {
            add_fallback_fonts(&cc.egui_ctx);
            Ok(Box::new(app::App::new()))
        }),
    )
}

/// The built-in font covers Latin, Greek and Cyrillic. File names can be in any
/// script, so add Windows' own fonts as fallbacks when they are present.
fn add_fallback_fonts(ctx: &egui::Context) {
    let dir = std::env::var("WINDIR")
        .map(|w| format!("{w}\\Fonts"))
        .unwrap_or_else(|_| r"C:\Windows\Fonts".into());
    let candidates = [
        "segoeui.ttf",
        "msyh.ttc",
        "msgothic.ttc",
        "malgun.ttf",
        "seguisym.ttf",
        "nirmala.ttf",
    ];
    let mut fonts = egui::FontDefinitions::default();
    let mut added = false;
    for name in candidates {
        if let Ok(bytes) = std::fs::read(format!("{dir}\\{name}")) {
            fonts
                .font_data
                .insert(name.into(), egui::FontData::from_owned(bytes).into());
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(family).or_default().push(name.into());
            }
            added = true;
        }
    }
    if added {
        ctx.set_fonts(fonts);
    }
}
