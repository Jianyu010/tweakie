//! `cargo run -p tweakie-probe [-- --screenshot out.jpg]`
//!
//! Captures context through this platform's driver and prints what the model would see,
//! plus the capture notes. The quickest way to check a driver while writing it.

use std::process::ExitCode;

use tweakie_driver::OsDriver;

fn current_driver() -> Box<dyn OsDriver> {
    #[cfg(target_os = "macos")]
    return Box::new(tweakie_driver_macos::MacDriver::new());
    #[cfg(windows)]
    return Box::new(tweakie_driver_windows::WindowsDriver::new());
    #[allow(unreachable_code)]
    Box::new(tweakie_driver::UnsupportedDriver)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut screenshot_path = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--screenshot" => screenshot_path = args.next(),
            _ => {
                eprintln!("usage: tweakie-probe [--screenshot <out.jpg>]");
                return ExitCode::from(2);
            }
        }
    }

    let driver = current_driver();
    println!("driver: {}", driver.platform().name());
    for p in driver.permissions() {
        println!("permission: {:?} = {:?}", p.permission, p.state);
    }

    let packet = tweakie_tools::api::capture_context(driver.as_ref());
    println!("---\n{}\n---", packet.describe());
    println!("chip: {}", packet.chip_summary());
    for issue in &packet.capture_issues {
        println!("note: {issue}");
    }

    if let (Some(path), Some(jpeg)) = (screenshot_path, &packet.screenshot_jpeg) {
        if let Err(e) = std::fs::write(&path, jpeg) {
            eprintln!("could not write {path}: {e}");
            return ExitCode::FAILURE;
        }
        println!("screenshot written to {path}");
    }
    ExitCode::SUCCESS
}
