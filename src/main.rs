mod app;
mod audio;
mod dsp;
mod tuning;
mod ui;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let terminal = ratatui::init();
    let result = app::run(terminal).await;
    ratatui::restore();
    result
}
