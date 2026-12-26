use clap::Parser;

mod common;
mod dcui;
mod installer;

#[derive(Parser)]
#[command(name = "vmm-appliance", about = "CoreVM Appliance Installer & DCUI")]
struct Cli {
    #[arg(long, value_enum)]
    mode: Mode,
}

#[derive(Clone, clap::ValueEnum)]
enum Mode {
    Installer,
    Dcui,
    PrepareController,
    /// Read-only preflight for a stopped CoreSAN service.
    CheckSan,
    /// Compare active CoreSAN status with the local DB. Read only, no IDs shown.
    DiagnoseSan,
    PrepareSan,
    ConfirmSan,
    CheckStorage,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.mode {
        Mode::Installer => installer::run()?,
        Mode::PrepareController => common::config::prepare_controller()?,
        Mode::PrepareSan => common::san::prepare_start(std::path::Path::new("/"))?,
        Mode::ConfirmSan => common::san::confirm_start(std::path::Path::new("/"))?,
        Mode::DiagnoseSan => println!("{}", dcui::check_local()?),
        Mode::CheckSan => common::san::check_start(std::path::Path::new("/"))?,
        Mode::CheckStorage => common::storage::check_server(std::path::Path::new("/"))?,
        Mode::Dcui => dcui::run()?,
    }
    Ok(())
}
