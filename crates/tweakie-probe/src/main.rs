//! `cargo run -p tweakie-probe [-- --screenshot out.jpg] [--attention <seconds>]`
//!
//! Captures context through this platform's driver and prints what the model would see,
//! plus the capture notes. The quickest way to check a driver while writing it. With
//! `--attention`, it first runs the Recorder for that many seconds (switch windows and click
//! around meanwhile) and adds its recent activity, as an ask would.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tweakie_driver::OsDriver;
use tweakie_recorder::api::Recorder;

fn current_driver() -> Arc<dyn OsDriver> {
    #[cfg(target_os = "macos")]
    return Arc::new(tweakie_driver_macos::MacDriver::new());
    #[cfg(windows)]
    return Arc::new(tweakie_driver_windows::WindowsDriver::new());
    #[allow(unreachable_code)]
    Arc::new(tweakie_driver::UnsupportedDriver)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut screenshot_path = None;
    let mut attention: Option<u64> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--screenshot" => screenshot_path = args.next(),
            "--attention" => attention = args.next().and_then(|s| s.parse().ok()),
            _ => {
                eprintln!("usage: tweakie-probe [--screenshot <out.jpg>] [--attention <seconds>]");
                return ExitCode::from(2);
            }
        }
    }

    let driver = current_driver();
    println!("driver: {}", driver.platform().name());
    for p in driver.permissions() {
        println!("permission: {:?} = {:?}", p.permission, p.state);
    }

    let clip = attention.map(|secs| {
        let recorder = Recorder::new(driver.clone());
        recorder.start();
        println!("recording recent activity for {secs} s…");
        std::thread::sleep(Duration::from_secs(secs));
        let clip = recorder.snapshot(Duration::from_secs(600));
        let bytes: usize = clip.frames.iter().map(|f| f.jpeg.len()).sum();
        println!(
            "clip: {} frames ({} KB), {} events",
            clip.frames.len(),
            bytes / 1024,
            clip.events.len()
        );
        clip
    });

    let mut packet = tweakie_tools::api::capture_context(driver.as_ref());
    if let Some(clip) = &clip {
        tweakie_runtime::api::attach_attention(&mut packet, clip);
    }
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
