//! `cargo run -p tweakie-probe [-- --screenshot out.jpg] [--ui-tree]`
//!
//! Captures context through this platform's driver and prints what the model would see,
//! plus the capture notes. `--ui-tree` also prints the focused window's UI tree. The quickest
//! way to check a driver while writing it.

use std::process::ExitCode;

use tweakie_driver::{OsDriver, UiNode, UiTreeRequest};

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
    let mut show_tree = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--screenshot" => screenshot_path = args.next(),
            "--ui-tree" => show_tree = true,
            _ => {
                eprintln!("usage: tweakie-probe [--screenshot <out.jpg>] [--ui-tree]");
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

    if show_tree {
        match driver.ui_tree(&UiTreeRequest::default()) {
            Ok(tree) => {
                let count = print_tree(&tree, 0);
                println!("ui_tree: {count} nodes");
            }
            Err(error) => println!("note: {error}"),
        }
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

/// Print one node per line, indented by depth; returns the number of nodes printed.
fn print_tree(node: &UiNode, depth: usize) -> usize {
    let indent = "  ".repeat(depth);
    let name = node.name.as_deref().unwrap_or_default();
    let value = node
        .value
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|value| format!(" value={value:?}"))
        .unwrap_or_default();
    let bounds = node
        .bounds
        .map(|bounds| {
            format!(
                " [{:.2},{:.2} {:.2}x{:.2}]",
                bounds.x, bounds.y, bounds.width, bounds.height
            )
        })
        .unwrap_or_default();
    let focused = if node.focused { " focused" } else { "" };
    println!(
        "{indent}{:?}/{} {name:?}{bounds}{value}{focused}",
        node.role, node.platform_role
    );
    1 + node
        .children
        .iter()
        .map(|child| print_tree(child, depth + 1))
        .sum::<usize>()
}
