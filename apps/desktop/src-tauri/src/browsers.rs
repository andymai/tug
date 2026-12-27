use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value};

pub const HOST_NAME: &str = "io.github.andymai.tug";
// The zip's ID comes from its key, and the Chrome Web Store gives its item another:
// both copies must reach Tug.
const CHROMIUM_ORIGINS: &[&str] = &[
    "chrome-extension://adkjolghaomejbdpmjgloncdniplghfg/",
    "chrome-extension://jcglgdndkaeckbefkdochpgihlnnfoib/",
];
const FIREFOX_EXTENSIONS: &[&str] = &["tug@andymai.github.io"];
const FIREFOX_FLATPAK: &str = "org.mozilla.firefox";
// Each writer stages its own file: a release start and `tug browsers` can
// write the same manifest or host at once.
static STAGED: AtomicU64 = AtomicU64::new(0);

const CHROMIUM: &[(&str, &str, &str)] = &[
    ("Google Chrome", "google-chrome", "com.google.Chrome"),
    ("Chromium", "chromium", "org.chromium.Chromium"),
    ("Brave", "BraveSoftware/Brave-Browser", "com.brave.Browser"),
    ("Vivaldi", "vivaldi", "com.vivaldi.Vivaldi"),
    ("Microsoft Edge", "microsoft-edge", "com.microsoft.Edge"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Chromium,
    Firefox,
}

#[derive(Debug)]
struct Target {
    name: String,
    family: Family,
    markers: Vec<PathBuf>,
    manifests: PathBuf,
    flatpak: Option<(&'static str, PathBuf)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Registered,
    NeedsPermission { app: String },
    Failed(String),
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registered => f.write_str("Registered"),
            Self::NeedsPermission { app } => write!(
                f,
                "Needs permission to reach Tug outside its sandbox: flatpak override --user --talk-name=org.freedesktop.Flatpak {app}"
            ),
            Self::Failed(reason) => write!(f, "Failed: {reason}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub browser: String,
    pub status: Status,
}

#[derive(Debug, Clone)]
pub struct Places {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
}

impl Places {
    pub fn from_env() -> Option<Self> {
        let absolute = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let home = absolute("HOME")?;
        let config = absolute("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let data = absolute("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local").join("share"));
        Some(Self { home, config, data })
    }
}

fn targets(places: &Places) -> Vec<Target> {
    let mut all = Vec::new();
    for &(name, dir, app) in CHROMIUM {
        let native = places.config.join(dir);
        all.push(Target {
            name: name.into(),
            family: Family::Chromium,
            markers: vec![native.join("Local State")],
            manifests: native.join("NativeMessagingHosts"),
            flatpak: None,
        });
        let sandbox = places.home.join(".var").join("app").join(app);
        let config = sandbox.join("config").join(dir);
        all.push(Target {
            name: format!("{name} (Flatpak)"),
            family: Family::Chromium,
            markers: vec![config.join("Local State")],
            manifests: config.join("NativeMessagingHosts"),
            flatpak: Some((app, sandbox)),
        });
    }
    let profiles = |base: &Path| base.join("firefox").join("profiles.ini");
    all.push(Target {
        name: "Firefox".into(),
        family: Family::Firefox,
        markers: vec![
            profiles(&places.home.join(".mozilla")),
            profiles(&places.config.join("mozilla")),
        ],
        manifests: places.home.join(".mozilla").join("native-messaging-hosts"),
        flatpak: None,
    });
    let sandbox = places.home.join(".var").join("app").join(FIREFOX_FLATPAK);
    all.push(Target {
        name: "Firefox (Flatpak)".into(),
        family: Family::Firefox,
        markers: vec![
            profiles(&sandbox.join(".mozilla")),
            profiles(&sandbox.join("config").join("mozilla")),
        ],
        manifests: sandbox.join(".mozilla").join("native-messaging-hosts"),
        flatpak: Some((FIREFOX_FLATPAK, sandbox)),
    });
    all
}

pub fn host_path(places: &Places) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("couldn't find tug: {e}"))?;
    let host = exe
        .parent()
        .ok_or("couldn't find tug's folder")?
        .join("tug-host");
    if !host.is_file() {
        return Err(format!("tug-host isn't next to tug at {}", host.display()));
    }
    match std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|image| image.is_absolute())
    {
        Some(image) => settle(
            &host,
            &image,
            &places.data.join(tug_ipc::APP_ID).join("host"),
        ),
        None => Ok(host),
    }
}

// An AppImage's files exist only while it runs, so the host moves out, beside a
// `tug` that starts the AppImage for tug-host to launch.
fn settle(host: &Path, image: &Path, dir: &Path) -> Result<PathBuf, String> {
    let Some(image) = image.to_str() else {
        return Err(format!("{} isn't valid UTF-8", image.display()));
    };
    let bytes = fs::read(host).map_err(|e| format!("couldn't read {}: {e}", host.display()))?;
    let settled = dir.join("tug-host");
    let tug = dir.join("tug");
    let launcher = format!("#!/bin/sh\nexec {} \"$@\"\n", quoted(image));
    for (path, contents) in [(&settled, bytes.as_slice()), (&tug, launcher.as_bytes())] {
        write_file(path, contents, 0o755)
            .map_err(|e| format!("couldn't write {}: {e}", path.display()))?;
    }
    Ok(settled)
}

// An AppImage's launcher puts its own libraries and plugins first in these;
// a host program then loads them and fails (flatpak: a glib symbol lookup error).
const LAUNCHER_PATHS: &[&str] = &[
    "LD_LIBRARY_PATH",
    "PATH",
    "XDG_DATA_DIRS",
    "PERLLIB",
    "PYTHONPATH",
    "PYTHONHOME",
    "QT_PLUGIN_PATH",
    "GST_PLUGIN_SYSTEM_PATH",
    "GST_PLUGIN_SYSTEM_PATH_1_0",
    "GSETTINGS_SCHEMA_DIR",
    "GIO_MODULE_DIR",
    "GI_TYPELIB_PATH",
    "GTK_PATH",
    "GTK_DATA_PREFIX",
    "GTK_EXE_PREFIX",
    "GTK_IM_MODULE_FILE",
    "GDK_PIXBUF_MODULE_FILE",
];

pub fn host_env(
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, Option<OsString>)> {
    let (Some(appdir), Some(_)) = (lookup("APPDIR"), lookup("APPIMAGE")) else {
        return Vec::new();
    };
    let appdir = PathBuf::from(appdir);
    LAUNCHER_PATHS
        .iter()
        .filter_map(|&name| {
            let value = lookup(name)?;
            let kept: Vec<PathBuf> = std::env::split_paths(&value)
                .filter(|entry| !entry.as_os_str().is_empty() && !entry.starts_with(&appdir))
                .collect();
            let next = (!kept.is_empty())
                .then(|| std::env::join_paths(kept).ok())
                .flatten();
            (next.as_ref() != Some(&value)).then_some((name, next))
        })
        .collect()
}

pub fn host_command(program: &str) -> Command {
    let mut command = Command::new(program);
    for (name, value) in host_env(|name| std::env::var_os(name)) {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

pub fn flatpak_permission(app: &str) -> Option<bool> {
    let output = host_command("flatpak")
        .args(["info", "--show-permissions", app])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| talks(&String::from_utf8_lossy(&output.stdout)))
}

fn talks(permissions: &str) -> bool {
    permissions.lines().any(|line| {
        matches!(
            line.trim(),
            "org.freedesktop.Flatpak=talk" | "org.freedesktop.Flatpak=own"
        )
    })
}

pub fn register(
    places: &Places,
    host: &Path,
    permission: &dyn Fn(&str) -> Option<bool>,
) -> Vec<Report> {
    targets(places)
        .into_iter()
        .filter(|target| target.markers.iter().any(|marker| marker.is_file()))
        .filter_map(|target| {
            let status = match &target.flatpak {
                None => install(&target, host),
                Some((app, sandbox)) => match permission(app) {
                    None => return None,
                    Some(false) => Status::NeedsPermission {
                        app: (*app).to_owned(),
                    },
                    Some(true) => bridge(&target, sandbox, host),
                },
            };
            Some(Report {
                browser: target.name,
                status,
            })
        })
        .collect()
}

fn install(target: &Target, path: &Path) -> Status {
    let Some(path) = path.to_str() else {
        return Status::Failed(format!("{} isn't valid UTF-8", path.display()));
    };
    let file = target.manifests.join(format!("{HOST_NAME}.json"));
    match write_file(&file, &manifest(target.family, path), 0o644) {
        Ok(()) => Status::Registered,
        Err(e) => Status::Failed(format!("couldn't write {}: {e}", file.display())),
    }
}

fn bridge(target: &Target, sandbox: &Path, host: &Path) -> Status {
    let Some(host_text) = host.to_str() else {
        return Status::Failed(format!("{} isn't valid UTF-8", host.display()));
    };
    let wrapper = sandbox.join("data").join(tug_ipc::APP_ID).join("tug-host");
    let script = format!(
        "#!/bin/sh\nexec flatpak-spawn --host --env=XDG_RUNTIME_DIR=\"$XDG_RUNTIME_DIR\" {} \"$@\"\n",
        quoted(host_text)
    );
    match write_file(&wrapper, script.as_bytes(), 0o755) {
        Ok(()) => install(target, &wrapper),
        Err(e) => Status::Failed(format!("couldn't write {}: {e}", wrapper.display())),
    }
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn manifest(family: Family, path: &str) -> Vec<u8> {
    let mut fields = Map::new();
    fields.insert("name".into(), HOST_NAME.into());
    fields.insert("description".into(), "Tug".into());
    fields.insert("path".into(), path.into());
    fields.insert("type".into(), "stdio".into());
    let (key, allowed) = match family {
        Family::Chromium => ("allowed_origins", CHROMIUM_ORIGINS),
        Family::Firefox => ("allowed_extensions", FIREFOX_EXTENSIONS),
    };
    fields.insert(key.into(), allowed.into());
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(fields)).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

fn write_file(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    write_staged(path, bytes, mode, &STAGED)
}

fn write_staged(path: &Path, bytes: &[u8], mode: u32, numbers: &AtomicU64) -> io::Result<()> {
    if fs::read(path).is_ok_and(|old| old == bytes) {
        return fs::set_permissions(path, Permissions::from_mode(mode));
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    fs::create_dir_all(dir)?;
    let (staged, file) = stage(dir, name, mode, numbers)?;
    let result = fill(file, bytes, mode).and_then(|()| fs::rename(&staged, path));
    if result.is_err() {
        let _removed = fs::remove_file(&staged);
    }
    result
}

// A crash can leave a staged file behind, and a later Tug can get the same process ID.
// Another Tug can also have that ID in its sandbox, so a file that is there stays.
fn stage(dir: &Path, name: &OsStr, mode: u32, numbers: &AtomicU64) -> io::Result<(PathBuf, File)> {
    loop {
        let mut staged = name.to_os_string();
        staged.push(format!(
            ".{}-{}.new",
            std::process::id(),
            numbers.fetch_add(1, Ordering::Relaxed)
        ));
        let staged = dir.join(staged);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&staged)
        {
            Ok(file) => return Ok((staged, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

fn fill(mut file: File, bytes: &[u8], mode: u32) -> io::Result<()> {
    file.write_all(bytes)?;
    file.set_permissions(Permissions::from_mode(mode))
}

pub fn register_everywhere() -> Result<Vec<Report>, String> {
    let places = Places::from_env().ok_or("HOME is not set")?;
    let host = host_path(&places)?;
    Ok(register(&places, &host, &flatpak_permission))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::os::unix::fs::MetadataExt;

    use super::*;

    fn places() -> (tempfile::TempDir, Places) {
        let dir = tempfile::tempdir().unwrap();
        let places = Places {
            home: dir.path().join("home"),
            config: dir.path().join("home").join(".config"),
            data: dir.path().join("home").join(".local").join("share"),
        };
        (dir, places)
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn report(browser: &str, status: Status) -> Report {
        Report {
            browser: browser.into(),
            status,
        }
    }

    const HOST: &str = "/opt/tug/tug-host";

    #[test]
    fn a_browser_that_never_ran_is_left_alone() {
        let (_dir, places) = places();
        fs::create_dir_all(places.config.join("chromium").join("NativeMessagingHosts")).unwrap();
        fs::create_dir_all(places.home.join(".mozilla").join("native-messaging-hosts")).unwrap();
        assert_eq!(
            register(&places, Path::new(HOST), &|_| Some(true)),
            Vec::new()
        );
        assert!(
            fs::read_dir(places.config.join("chromium").join("NativeMessagingHosts"))
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn native_browsers_point_at_the_host() {
        let (_dir, places) = places();
        touch(&places.config.join("google-chrome").join("Local State"));
        touch(
            &places
                .config
                .join("BraveSoftware")
                .join("Brave-Browser")
                .join("Local State"),
        );
        touch(
            &places
                .config
                .join("mozilla")
                .join("firefox")
                .join("profiles.ini"),
        );

        assert_eq!(
            register(&places, Path::new(HOST), &|_| None),
            vec![
                report("Google Chrome", Status::Registered),
                report("Brave", Status::Registered),
                report("Firefox", Status::Registered),
            ]
        );
        let chrome = read(
            &places
                .config
                .join("google-chrome")
                .join("NativeMessagingHosts")
                .join("io.github.andymai.tug.json"),
        );
        assert_eq!(
            chrome,
            serde_json::json!({
                "name": "io.github.andymai.tug",
                "description": "Tug",
                "path": HOST,
                "type": "stdio",
                "allowed_origins": [
                    "chrome-extension://adkjolghaomejbdpmjgloncdniplghfg/",
                    "chrome-extension://jcglgdndkaeckbefkdochpgihlnnfoib/",
                ],
            })
        );
        let firefox = read(
            &places
                .home
                .join(".mozilla")
                .join("native-messaging-hosts")
                .join("io.github.andymai.tug.json"),
        );
        assert_eq!(firefox["path"], HOST);
        assert_eq!(
            firefox["allowed_extensions"],
            serde_json::json!(["tug@andymai.github.io"])
        );
        assert!(firefox.get("allowed_origins").is_none());
    }

    #[test]
    fn a_flatpak_browser_that_may_reach_the_host_gets_a_bridge() {
        let (_dir, places) = places();
        let sandbox = places
            .home
            .join(".var")
            .join("app")
            .join("com.google.Chrome");
        touch(
            &sandbox
                .join("config")
                .join("google-chrome")
                .join("Local State"),
        );

        let asked = std::cell::RefCell::new(Vec::new());
        let reports = register(&places, Path::new(HOST), &|app| {
            asked.borrow_mut().push(app.to_owned());
            Some(true)
        });
        assert_eq!(
            reports,
            vec![report("Google Chrome (Flatpak)", Status::Registered)]
        );
        assert_eq!(asked.into_inner(), vec!["com.google.Chrome".to_owned()]);

        let wrapper = sandbox
            .join("data")
            .join("io.github.andymai.Tug")
            .join("tug-host");
        assert_eq!(
            fs::read_to_string(&wrapper).unwrap(),
            "#!/bin/sh\nexec flatpak-spawn --host --env=XDG_RUNTIME_DIR=\"$XDG_RUNTIME_DIR\" '/opt/tug/tug-host' \"$@\"\n"
        );
        assert_eq!(fs::metadata(&wrapper).unwrap().mode() & 0o777, 0o755);
        let manifest = read(
            &sandbox
                .join("config")
                .join("google-chrome")
                .join("NativeMessagingHosts")
                .join("io.github.andymai.tug.json"),
        );
        assert_eq!(manifest["path"], wrapper.to_str().unwrap());
    }

    #[test]
    fn a_flatpak_browser_without_permission_gets_the_command_and_no_files() {
        let (_dir, places) = places();
        let sandbox = places.home.join(".var").join("app").join(FIREFOX_FLATPAK);
        touch(
            &sandbox
                .join(".mozilla")
                .join("firefox")
                .join("profiles.ini"),
        );
        touch(
            &places
                .home
                .join(".var")
                .join("app")
                .join("com.vivaldi.Vivaldi")
                .join("config")
                .join("vivaldi")
                .join("Local State"),
        );

        let reports = register(&places, Path::new(HOST), &|app| {
            (app == FIREFOX_FLATPAK).then_some(false)
        });
        assert_eq!(
            reports,
            vec![report(
                "Firefox (Flatpak)",
                Status::NeedsPermission {
                    app: FIREFOX_FLATPAK.into()
                }
            )]
        );
        assert!(
            !sandbox
                .join(".mozilla")
                .join("native-messaging-hosts")
                .exists()
        );
        assert!(!sandbox.join("data").exists());
        assert!(reports[0].status.to_string().ends_with(
            "flatpak override --user --talk-name=org.freedesktop.Flatpak org.mozilla.firefox"
        ));
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| Path::new(name).extension().is_some_and(|e| e == "new"))
            .collect()
    }

    #[test]
    fn writers_at_once_each_land_a_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hosts").join("io.github.andymai.tug.json");
        let contents: Vec<Vec<u8>> = (1..=8).map(|n| vec![b'a' + n; n as usize * 4096]).collect();
        std::thread::scope(|scope| {
            for bytes in &contents {
                let file = &file;
                scope.spawn(move || {
                    for _ in 0..50 {
                        write_file(file, bytes, 0o644).unwrap();
                    }
                });
            }
        });
        assert!(contents.contains(&fs::read(&file).unwrap()));
        assert_eq!(leftovers(file.parent().unwrap()), Vec::<String>::new());
    }

    #[test]
    fn a_file_that_a_crash_left_behind_stops_no_write() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("io.github.andymai.tug.json");
        for number in 0..3 {
            let name = format!(
                "io.github.andymai.tug.json.{}-{number}.new",
                std::process::id()
            );
            fs::write(dir.path().join(name), "half").unwrap();
        }

        let numbers = AtomicU64::new(0);
        write_staged(&file, b"whole", 0o644, &numbers).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"whole");
        assert_eq!(leftovers(dir.path()).len(), 3);
        assert_eq!(numbers.into_inner(), 4, "it tried each name that was taken");
    }

    #[test]
    fn a_write_that_fails_says_why_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("tug-host");
        fs::create_dir(&folder).unwrap();
        let taken = write_file(&folder, b"host", 0o755).unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::IsADirectory);

        let long = dir.path().join("x".repeat(255));
        let refused = write_file(&long, b"host", 0o755).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidFilename);
        assert_eq!(leftovers(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn an_unchanged_manifest_is_not_rewritten_and_a_changed_one_is() {
        let (_dir, places) = places();
        touch(&places.config.join("chromium").join("Local State"));
        let file = places
            .config
            .join("chromium")
            .join("NativeMessagingHosts")
            .join("io.github.andymai.tug.json");

        register(&places, Path::new(HOST), &|_| None);
        let first = fs::metadata(&file).unwrap().ino();
        register(&places, Path::new(HOST), &|_| None);
        assert_eq!(fs::metadata(&file).unwrap().ino(), first);

        register(&places, Path::new("/usr/bin/tug-host"), &|_| None);
        assert_eq!(read(&file)["path"], "/usr/bin/tug-host");
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o644);
        assert_eq!(leftovers(file.parent().unwrap()), Vec::<String>::new());
    }

    #[test]
    fn an_appimage_host_moves_out_beside_a_tug_that_starts_the_image() {
        let dir = tempfile::tempdir().unwrap();
        let mounted = dir.path().join("mount").join("tug-host");
        fs::create_dir_all(mounted.parent().unwrap()).unwrap();
        fs::write(&mounted, b"\x7fELF host").unwrap();
        let image = dir.path().join("Tug's 1.0.AppImage");
        fs::write(&image, "#!/bin/sh\nprintf '%s,' \"$@\"\n").unwrap();
        fs::set_permissions(&image, Permissions::from_mode(0o755)).unwrap();
        let out = dir.path().join("data").join("host");

        let settled = settle(&mounted, &image, &out).unwrap();
        assert_eq!(settled, out.join("tug-host"));
        assert_eq!(fs::read(&settled).unwrap(), b"\x7fELF host");
        assert_eq!(fs::metadata(&settled).unwrap().mode() & 0o777, 0o755);
        let started = Command::new(out.join("tug"))
            .args(["add", "a b"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(started.stdout).unwrap(), "add,a b,");
    }

    #[test]
    fn host_programs_lose_what_an_appimage_launcher_added() {
        let env = |name: &str| -> Option<OsString> {
            match name {
                "APPDIR" => Some("/tmp/.mount_TugX".into()),
                "APPIMAGE" => Some("/home/u/Applications/Tug.AppImage".into()),
                "LD_LIBRARY_PATH" => {
                    Some("/tmp/.mount_TugX/usr/lib/:/tmp/.mount_TugX/lib/:".into())
                }
                "PATH" => Some("/tmp/.mount_TugX/usr/bin/:/usr/local/bin:/usr/bin".into()),
                "XDG_DATA_DIRS" => Some("/tmp/.mount_TugX/usr/share:/usr/share".into()),
                "GIO_MODULE_DIR" => Some("/tmp/.mount_TugX//usr/lib/gio/modules".into()),
                "PYTHONPATH" => Some("/home/u/py".into()),
                _ => None,
            }
        };
        let mut changes = host_env(env);
        changes.sort();
        assert_eq!(
            changes,
            vec![
                ("GIO_MODULE_DIR", None),
                ("LD_LIBRARY_PATH", None),
                ("PATH", Some("/usr/local/bin:/usr/bin".into())),
                ("XDG_DATA_DIRS", Some("/usr/share".into())),
            ]
        );
        assert_eq!(
            host_env(|name| (name == "PATH").then(|| "/usr/bin".into())),
            Vec::new()
        );
    }

    #[test]
    fn quoting_survives_the_shell() {
        let path = "/home/o'brien/tug $HOME/`x`/tug-host";
        let output = Command::new("sh")
            .args(["-c", &format!("printf %s {}", quoted(path))])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), path);
    }

    #[test]
    fn only_a_talk_or_own_rule_counts_as_permission() {
        let listed = |rule: &str| {
            format!(
                "[Context]\nshared=network;ipc;\n\n[Session Bus Policy]\norg.kde.StatusNotifierWatcher=talk\n{rule}\n"
            )
        };
        assert!(talks(&listed("org.freedesktop.Flatpak=talk")));
        assert!(talks(&listed("org.freedesktop.Flatpak=own")));
        assert!(!talks(&listed("org.freedesktop.Flatpak=none")));
        assert!(!talks(&listed("org.freedesktop.Flatpak.Foo=talk")));
    }
}
