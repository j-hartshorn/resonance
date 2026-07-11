mod app;
mod audio;
mod dsp;
mod tuning;
mod ui;

use audio::capture::Capture;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let capture = match Capture::start() {
        Ok(capture) => capture,
        Err(err) => {
            eprintln!("{}", err.message());
            std::process::exit(1);
        }
    };
    let terminal = ratatui::init();
    let result = app::run(terminal, capture).await;
    ratatui::restore();
    result
}
