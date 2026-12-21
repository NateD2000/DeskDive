//! Fork (B2): move, copy and folder creation done directly instead of by
//! dragging in Explorer. Files only, inside the user's home folder, never over
//! an existing file. Moves and copies always wait for a Confirm (see `gate`).
// shortcut: Stop cannot interrupt a copy that has started; copy in chunks if
// people start moving very large files.
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Added to the tool description, only when the feature is on.
pub(crate) const HELP: &str = " For files prefer move_file or copy_file with target \"C:\\full\\source.ext -> C:\\full\\destination.ext\", or make_folder with a full folder path. These work inside the user's home folder and never overwrite.";

pub fn enable(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// What the Confirm pill calls it, or None when `intent` is not a file action.
pub(crate) fn label(intent: &str) -> Option<&'static str> {
    if !enabled() {
        return None;
    }
    match intent.to_ascii_lowercase().as_str() {
        "move_file" => Some("Move file"),
        "copy_file" => Some("Copy file"),
        "make_folder" => Some("New folder"),
        _ => None,
    }
}

/// The paths without the home folder, so both ends fit on the pill.
pub(crate) fn short(target: &str) -> String {
    match std::env::home_dir() {
        Some(home) => target.replace(&format!("{}\\", home.display()), ""),
        None => target.to_owned(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileStep {
    Move(PathBuf, PathBuf),
    Copy(PathBuf, PathBuf),
    MakeFolder(PathBuf),
}

/// Checks the request against the real file system without changing anything.
pub(super) fn plan(intent: &str, target: &str) -> Result<FileStep, String> {
    let home = std::env::home_dir().ok_or("Home folder unavailable")?;
    plan_in(&home, intent, target)
}

fn plan_in(home: &Path, intent: &str, target: &str) -> Result<FileStep, String> {
    let home = home.canonicalize().map_err(|e| e.to_string())?;
    let intent = intent.to_ascii_lowercase();
    if intent == "make_folder" {
        return Ok(FileStep::MakeFolder(new_path(&home, target)?));
    }
    // `>` cannot appear in a Windows file name.
    let (from, to) = target
        .split_once(" -> ")
        .ok_or("Expected \"source -> destination\"")?;
    let from = checked(from)?;
    // The entry itself, not what a link points at.
    if !fs::symlink_metadata(&from).is_ok_and(|m| m.is_file()) {
        return Err("The source is not an existing file".into());
    }
    let from = from.canonicalize().map_err(|e| e.to_string())?;
    inside(&home, &from)?;
    let to = new_path(&home, to)?;
    match intent.as_str() {
        "move_file" => Ok(FileStep::Move(from, to)),
        "copy_file" => Ok(FileStep::Copy(from, to)),
        _ => Err("Unsupported file action".into()),
    }
}

fn checked(text: &str) -> Result<PathBuf, String> {
    let text = text.trim().trim_matches('"');
    let path = Path::new(text);
    // A colon after the drive names a hidden data stream. Windows drops
    // trailing dots and spaces, so such a name is not the one shown.
    // Invisible and text-reversing characters could disguise a name on the pill.
    let odd = text.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    })
        || cfg!(windows) && text.chars().skip(2).any(|c| c == ':')
        || path.components().any(|c| match c {
            Component::ParentDir => true,
            Component::Normal(name) => name.to_string_lossy().ends_with(['.', ' ']),
            _ => false,
        });
    if !path.is_absolute() || odd {
        return Err("Expected a full, plain path".into());
    }
    Ok(path.to_owned())
}

/// A path that does not exist yet, in a real folder that does.
fn new_path(home: &Path, text: &str) -> Result<PathBuf, String> {
    let path = checked(text)?;
    let name = path.file_name().ok_or("Expected a full, plain path")?;
    // Resolving the parent means a link cannot lead outside the home folder.
    let parent = path
        .parent()
        .and_then(|p| p.canonicalize().ok())
        .ok_or("The destination folder does not exist")?;
    let path = parent.join(name);
    inside(home, &path)?;
    if fs::symlink_metadata(&path).is_ok() {
        return Err("The destination already exists. Give a full new path.".into());
    }
    Ok(path)
}

/// How long ago an existing file inside the home folder last changed.
pub(super) fn age(target: &str) -> Result<Option<std::time::Duration>, String> {
    let home = std::env::home_dir().ok_or("Home folder unavailable")?;
    let home = home.canonicalize().map_err(|e| e.to_string())?;
    let path = checked(target)?;
    let path = path.canonicalize().map_err(|_| "The file does not exist")?;
    inside(&home, &path)?;
    let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("That is not a file".into());
    }
    Ok(meta.modified().ok().and_then(|at| at.elapsed().ok()))
}

/// Settings, keys and folders whose files run by themselves are off limits.
fn inside(home: &Path, path: &Path) -> Result<(), String> {
    let rest = path
        .strip_prefix(home)
        .map_err(|_| "Only files inside the home folder are allowed")?;
    let blocked = rest.components().any(|c| {
        let name = c.as_os_str().to_string_lossy().to_lowercase();
        name.starts_with('.')
            || matches!(
                name.as_str(),
                "appdata" | "powershell" | "windowspowershell"
            )
    });
    if blocked {
        return Err("Settings folders are off limits".into());
    }
    Ok(())
}

impl FileStep {
    pub(super) fn done(&self) -> &'static str {
        match self {
            Self::Move(..) => "File moved",
            Self::Copy(..) => "File copied",
            Self::MakeFolder(_) => "Folder created",
        }
    }

    pub(super) fn run(&self) -> io::Result<()> {
        match self {
            Self::Move(from, to) => transfer(from, to, true),
            Self::Copy(from, to) => transfer(from, to, false),
            Self::MakeFolder(path) => fs::create_dir(path),
        }
    }
}

/// Windows refuses an existing destination in the same call, so nothing can
/// slip in after the check. CopyFile also keeps the "downloaded from the
/// internet" mark that a plain read and write would lose.
#[cfg(windows)]
fn transfer(from: &Path, to: &Path, moving: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{CopyFileW, MOVEFILE_COPY_ALLOWED, MoveFileExW};
    let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
    let (from, to) = (wide(from), wide(to));
    let ok = unsafe {
        if moving {
            MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_COPY_ALLOWED)
        } else {
            CopyFileW(from.as_ptr(), to.as_ptr(), 1)
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn transfer(from: &Path, to: &Path, moving: bool) -> io::Result<()> {
    // Linking fails when the destination exists, unlike rename.
    if moving {
        fs::hard_link(from, to)?;
        return fs::remove_file(from);
    }
    let mut out = fs::File::create_new(to)?;
    io::copy(&mut fs::File::open(from)?, &mut out).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrow(from: &Path, to: &Path) -> String {
        format!("{} -> {}", from.display(), to.display())
    }

    #[test]
    fn moves_and_copies_without_ever_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (a, b, c) = (home.join("a.txt"), home.join("b.txt"), home.join("c.txt"));
        fs::write(&a, "a").unwrap();
        plan_in(home, "copy_file", &arrow(&a, &b))
            .unwrap()
            .run()
            .unwrap();
        let step = plan_in(home, "move_file", &arrow(&a, &c)).unwrap();
        // Something else creates the destination after the check.
        fs::write(&c, "keep").unwrap();
        assert!(step.run().is_err());
        assert_eq!(fs::read_to_string(&c).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&b).unwrap(), "a");
        assert!(plan_in(home, "copy_file", &arrow(&a, &b)).is_err());

        fs::remove_file(&c).unwrap();
        step.run().unwrap();
        assert!(!a.exists() && c.exists());

        let folder = home.join("New");
        let make = plan_in(home, "make_folder", &folder.display().to_string()).unwrap();
        make.run().unwrap();
        assert!(folder.is_dir());
    }

    #[test]
    fn refuses_paths_outside_home_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("me");
        for sub in [".ssh", "AppData", "Docs"] {
            fs::create_dir_all(home.join(sub)).unwrap();
        }
        let ok = home.join("a.txt");
        fs::write(&ok, "a").unwrap();
        fs::write(home.join(".ssh").join("key"), "k").unwrap();
        fs::write(dir.path().join("out.txt"), "o").unwrap();
        for (from, to) in [
            (ok.clone(), dir.path().join("b.txt")),
            (dir.path().join("out.txt"), home.join("b.txt")),
            (home.join(".ssh").join("key"), home.join("b.txt")),
            (ok.clone(), home.join("AppData").join("b.txt")),
            (ok.clone(), home.join("Docs").join("..").join("b.txt")),
            (home.join("Docs"), home.join("Docs2")),
            (ok.clone(), home.join("b.txt.")),
            (PathBuf::from("a.txt"), home.join("b.txt")),
            (ok.clone(), home.join("b\u{202e}txt.exe")),
            (ok.clone(), home.join("Docs")),
        ] {
            assert!(
                plan_in(&home, "move_file", &arrow(&from, &to)).is_err(),
                "{from:?} -> {to:?}"
            );
        }
        #[cfg(windows)]
        assert!(plan_in(&home, "copy_file", &arrow(&ok, &home.join("b.txt:x"))).is_err());
        assert!(
            plan_in(
                &home,
                "move_file",
                &arrow(&ok, &home.join("Docs").join("b.txt"))
            )
            .is_ok()
        );
    }
}
