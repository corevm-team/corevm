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
    CheckSan,
    CheckStorage,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.mode {
        Mode::Installer => installer::run()?,
        Mode::PrepareController => common::config::prepare_controller()?,
        Mode::CheckSan => common::san::check_start(std::path::Path::new("/"))?,
        Mode::CheckStorage => common::storage::check_server(std::path::Path::new("/"))?,
        Mode::Dcui => dcui::run()?,
    }
    Ok(())
}
