mod coloring;
mod disk;
mod format;
#[cfg(test)]
mod image_tests;
mod lookup;
#[cfg(test)]
mod loop_tests;
mod map;
mod model;
mod panel;
mod parallel;
mod row;
mod scan;
mod sixel;
mod store;
mod terminal;
mod view;

use std::ffi::OsString;
use std::io::IsTerminal;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const USAGE: &str = "\
btratlas shows a btrfs filesystem as a map, and what it was like in earlier scans.

Usage:
  btratlas [PATH...]
      Show the scans of a filesystem; make one first if there are none. ? shows
      what the keys do. PATH can also be files that btratlas scan wrote.
  btratlas scan [--seconds N] [--output FILE] [PATH...]
      Scan the filesystem in about N seconds (default: 5), and keep the scan in
      /var/lib/btratlas (or in ~/.local/state/btratlas, if you aren't root).
      Then delete the scans there that are no longer needed: all of the last 2
      days are kept, then one a day for 60 days, then one a week.
      --output writes the scan to FILE instead, and deletes nothing.

PATH is a directory on a mounted btrfs filesystem (default: /), or a device, or
all devices or image files of a filesystem that isn't mounted.";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Command {
    Help,
    View { paths: Vec<PathBuf> },
    Scan { limit: Duration, output: Option<PathBuf>, paths: Vec<PathBuf> },
}

/// Parse the arguments `arguments`, without the program's name.
fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments = arguments.into_iter().peekable();
    let is_scan = arguments.next_if(|argument| argument == "scan").is_some();
    let mut limit = Duration::from_secs(5);
    let mut output = None;
    let mut paths = Vec::new();
    while let Some(argument) = arguments.next() {
        let text = argument.to_string_lossy();
        if text == "--help" || text == "-h" {
            return Ok(Command::Help);
        } else if text == "--seconds" && is_scan {
            let value = arguments.next().ok_or("--seconds needs a number")?;
            let seconds = value.to_str().and_then(|value| value.parse().ok()).filter(|seconds| (0.0..=1e6).contains(seconds));
            limit = Duration::from_secs_f64(seconds.ok_or_else(|| format!("--seconds needs a number, not {value:?}"))?);
        } else if text == "--output" && is_scan {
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
    Ok(if is_scan { Command::Scan { limit, output, paths } } else { Command::View { paths } })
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
    Ok(base.join("btratlas").join(fsid.to_string()))
}

/// Scan the filesystem that `paths` name (see USAGE) in about `limit`, and write the scan to `output`,
/// or to where the filesystem's scans are kept.
fn make_scan(paths: &[PathBuf], limit: Duration, output: Option<&Path>) -> Result<(), String> {
    if let Some(output) = output {
        store::check_output(output)?;
    }
    let devices = disk::find_devices(paths)?;
    let directory = scans_of(disk::superblock(&devices)?.fsid);
    // A scan that can't be read, of an older version perhaps, only means that this one starts anew.
    let previous = directory.as_ref().ok().and_then(|directory| store::list(directory).pop()).and_then(|(_, path)| store::read(&path).inspect_err(|error| eprintln!("btratlas: {error}")).ok());
    let scan = scan::scan(&devices, previous.as_ref(), limit, &|line| eprintln!("{line}"))?;
    if let Some(output) = output {
        return store::write(&scan, output);
    }
    let directory = directory?;
    // For this user only: what is where on a filesystem is nobody else's business.
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&directory).map_err(|error| format!("can't make {}: {error}", directory.display()))?;
    let path = directory.join(format!("{}.scan", scan.time));
    store::write(&scan, &path)?;
    println!("{}", path.display());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| "the clock is before 1970")?;
    store::thin(&directory, now)?;
    Ok(())
}

/// The file that remembers how large the map's pixels were.
fn settings_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|base| base.is_absolute());
    Some(base.or_else(|| Some(Path::new(&std::env::var_os("HOME")?).join(".config")))?.join("btratlas/pixels"))
}

/// Show the scans that `paths` name: scan files, or else the filesystem's own (see USAGE).
fn view(paths: &[PathBuf]) -> Result<(), String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err("the map needs a terminal".to_string());
    }
    let (scans, others): (Vec<&PathBuf>, Vec<&PathBuf>) = paths.iter().partition(|path| store::is_scan(path));
    let source = if others.is_empty() {
        view::Source { files: paths.to_vec(), directory: None, devices: None }
    } else if let Some(scan) = scans.first() {
        return Err(format!("{} is a scan, but {} isn't one that can be read", scan.display(), others[0].display()));
    } else {
        let devices = disk::find_devices(paths)?;
        let directory = scans_of(disk::superblock(&devices)?.fsid)?;
        if !store::list(&directory).iter().any(|(_, path)| store::read_outline(path).is_ok()) {
            make_scan(paths, Duration::from_secs(5), None)?;
        }
        view::Source { files: store::list(&directory).into_iter().map(|(_, path)| path).collect(), directory: Some(directory), devices: Some(devices) }
    };
    let settings = settings_file();
    let remembered = settings.as_ref().and_then(|path| std::fs::read_to_string(path).ok()).unwrap_or_default();
    let before = match remembered.trim() {
        // Characters instead of pixels.
        "none" => None,
        text => text.parse().ok().filter(|side| view::SIDES.contains(side)).or(Some(1)),
    };
    let after = view::show(source, before)?;
    if let Some(path) = settings.filter(|_| after != before) {
        let text = after.map_or("none".to_string(), |side| side.to_string());
        let result = std::fs::create_dir_all(path.parent().expect("it is in a directory")).and_then(|()| std::fs::write(&path, text + "\n"));
        result.map_err(|error| format!("couldn't remember the size of the map's pixels in {}: {error}", path.display()))?;
    }
    Ok(())
}

fn main() {
    let result = parse(std::env::args_os().skip(1)).and_then(|command| match command {
        Command::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Command::View { paths } => view(&paths),
        Command::Scan { limit, output, paths } => make_scan(&paths, limit, output.as_deref()),
    });
    if let Err(error) = result {
        eprintln!("btratlas: {error}");
        std::process::exit(1);
    }
}
