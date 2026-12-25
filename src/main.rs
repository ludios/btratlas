mod coloring;
mod disk;
mod format;
#[cfg(test)]
mod image_tests;
mod map;
mod model;
mod parallel;
mod scan;
mod store;

use std::ffi::OsString;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const USAGE: &str = "\
btrview shows a btrfs filesystem as a map, and what it was like in earlier scans.

Usage:
  btrview scan [--seconds N] [--output FILE] [PATH...]
      Scan the filesystem in about N seconds (default: 5), and keep the scan in
      /var/lib/btrview (or in ~/.local/state/btrview, if you aren't root).
      Then delete the scans there that are no longer needed: all of the last 2
      days are kept, then one a day for 60 days, then one a week.
      --output writes the scan to FILE instead, and deletes nothing.

PATH is a directory on a mounted btrfs filesystem (default: /), or a device, or
all devices or image files of a filesystem that isn't mounted.";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Scan { limit: Duration, output: Option<PathBuf>, paths: Vec<PathBuf> },
}

/// Parse the arguments `arguments`, without the program's name.
fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments = arguments.into_iter().peekable();
    if arguments.next_if(|argument| argument == "scan").is_none() {
        return Ok(Command::Help);
    }
    let mut limit = Duration::from_secs(5);
    let mut output = None;
    let mut paths = Vec::new();
    while let Some(argument) = arguments.next() {
        let text = argument.to_string_lossy();
        if text == "--help" || text == "-h" {
            return Ok(Command::Help);
        } else if text == "--seconds" {
            let value = arguments.next().ok_or("--seconds needs a number")?;
            let seconds = value.to_str().and_then(|value| value.parse().ok()).filter(|seconds| (0.0..=1e6).contains(seconds));
            limit = Duration::from_secs_f64(seconds.ok_or_else(|| format!("--seconds needs a number, not {value:?}"))?);
        } else if text == "--output" {
            output = Some(arguments.next().ok_or("--output needs a file")?.into());
        } else if text.starts_with('-') {
            return Err(format!("there is no option {text}"));
        } else {
            paths.push(argument.into());
        }
    }
    if paths.is_empty() {
        paths.push("/".into());
    }
    Ok(Command::Scan { limit, output, paths })
}

/// The directory in which the scans of the filesystem with the UUID `fsid` are kept.
fn scans_of(fsid: format::Uuid) -> Result<PathBuf, String> {
    let is_root = unsafe { libc::geteuid() } == 0;
    let base = if is_root {
        PathBuf::from("/var/lib")
    } else if let Some(state) = std::env::var_os("XDG_STATE_HOME").filter(|state| Path::new(state).is_absolute()) {
        PathBuf::from(state)
    } else {
        Path::new(&std::env::var_os("HOME").ok_or("HOME isn't set, so there is no place for the scans")?).join(".local/state")
    };
    Ok(base.join("btrview").join(fsid.to_string()))
}

/// Scan the filesystem that `paths` name (see USAGE) in about `limit`, and write the scan to `output`,
/// or to where the filesystem's scans are kept.
fn make_scan(paths: &[PathBuf], limit: Duration, output: Option<&Path>) -> Result<(), String> {
    let devices = disk::find_devices(paths)?;
    let directory = scans_of(disk::Filesystem::open(&devices)?.superblock.fsid)?;
    // A scan that can't be read, of an older version perhaps, only means that this one starts anew.
    let previous = store::list(&directory).pop().and_then(|(_, path)| store::read(&path).inspect_err(|error| eprintln!("btrview: {error}")).ok());
    let scan = scan::scan(&devices, previous.as_ref(), limit, &|line| eprintln!("{line}"))?;
    if let Some(output) = output {
        return store::write(&scan, output);
    }
    // For this user only: what is where on a filesystem is nobody else's business.
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&directory).map_err(|error| format!("can't make {}: {error}", directory.display()))?;
    let path = directory.join(format!("{}.scan", scan.time));
    store::write(&scan, &path)?;
    println!("{}", path.display());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| "the clock is before 1970")?;
    store::thin(&directory, now)?;
    Ok(())
}

fn main() {
    let result = parse(std::env::args_os().skip(1)).and_then(|command| match command {
        Command::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Command::Scan { limit, output, paths } => make_scan(&paths, limit, output.as_deref()),
    });
    if let Err(error) = result {
        eprintln!("btrview: {error}");
        std::process::exit(1);
    }
}
