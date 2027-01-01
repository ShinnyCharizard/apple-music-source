//! Before the native Windows worker, the FairPlay sign-in lived inside WSL2. It is copied out
//! once, so that upgrading does not sign anyone out.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Written once the copy was made, or the account signed out: nothing is copied after that.
const DONE: &str = "wsl-session-imported";
/// The launcher script the earlier versions wrote whenever they started their worker in WSL.
/// Without it there is nothing to look for, and WSL is not touched.
const USED_WSL: &str = "launch-worker.sh";
/// Where the copy is unpacked. It holds credentials.
const STAGING: &str = "wsl-import";
const TIMEOUT: Duration = Duration::from_secs(30);

pub struct Wsl {
    pub program: PathBuf,
    /// The tar that unpacks the copy on this side.
    pub tar: PathBuf,
}

impl Wsl {
    #[cfg(windows)]
    pub fn system() -> Wsl {
        let system32 =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
                .join("System32");
        let store = PathBuf::from(r"C:\Program Files\WSL\wsl.exe");
        Wsl {
            program: if store.is_file() {
                store
            } else {
                system32.join("wsl.exe")
            },
            tar: system32.join("tar.exe"),
        }
    }

    /// The distributions the earlier versions could have used.
    fn distros(&self) -> Vec<String> {
        let mut list = command(&self.program);
        list.args(["-l", "-q"]).env("WSL_UTF8", "1");
        let Some(out) = run(list) else {
            return Vec::new();
        };
        // Older WSL ignores WSL_UTF8 and prints UTF-16.
        String::from_utf8_lossy(&out)
            .replace('\0', "")
            .lines()
            .map(|l| {
                l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\u{fffd}')
            })
            .filter(|name| !name.is_empty())
            .filter(|name| {
                !["docker-desktop", "rancher-desktop", "podman-machine"]
                    .iter()
                    .any(|helper| name.to_ascii_lowercase().starts_with(helper))
            })
            .map(str::to_owned)
            .collect()
    }

    /// `program args...` in the home directory of `distro`, without a shell.
    fn in_home(&self, distro: &str, args: &[&str]) -> Option<Vec<u8>> {
        let mut cmd = command(&self.program);
        cmd.args(["-d", distro, "--cd", "~", "-e"]).args(args);
        run(cmd)
    }
}

fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// The command's output, if it succeeded within [`TIMEOUT`].
fn run(mut cmd: Command) -> Option<Vec<u8>> {
    let mut child = cmd.stdout(Stdio::piped()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).map(|_| out)
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().ok()?.ok()?;
                return status.success().then_some(out);
            }
            Ok(None) if started.elapsed() < TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Where the launcher script of the earlier versions kept this profile, under `$HOME`.
fn saved_dir(data_dir: &Path) -> String {
    let digest = Sha256::digest(data_dir.to_string_lossy().as_bytes());
    let hash: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!(".local/share/apple-music-fairplay/{hash}")
}

/// Copies the sign-in saved in WSL into `data_dir`, if there is one and this side has none.
pub fn import(wsl: &Wsl, data_dir: &Path) {
    let session = data_dir.join("session");
    if !data_dir.join(USED_WSL).exists()
        || data_dir.join(DONE).exists()
        || session.join("mpl_db").exists()
    {
        return;
    }
    let saved = saved_dir(data_dir);
    let staging = data_dir.join(STAGING);
    for distro in wsl.distros() {
        let Some(archive) = wsl.in_home(
            &distro,
            &[
                "tar",
                "-cf",
                "-",
                "--exclude=session.lock",
                "--exclude=session.pid",
                "-C",
                &saved,
                "session",
            ],
        ) else {
            continue;
        };
        let copied = unpack(wsl, &staging, &archive).and_then(|()| {
            let unpacked = staging.join("session");
            if !unpacked.join("mpl_db").is_dir() {
                return Err(std::io::Error::other("it holds no sign-in"));
            }
            if session.exists() {
                fs::remove_dir_all(&session)?;
            }
            fs::rename(unpacked, &session)
        });
        // The staging directory holds credentials: it never outlives the attempt.
        let _ = fs::remove_dir_all(&staging);
        match copied {
            Ok(()) => {
                log::info!("copied the FairPlay sign-in saved in WSL ({distro})");
                mark_done(data_dir);
                return;
            }
            Err(e) => log::warn!("could not copy the sign-in saved in WSL ({distro}): {e}"),
        }
    }
}

fn unpack(wsl: &Wsl, staging: &Path, archive: &[u8]) -> std::io::Result<()> {
    if staging.exists() {
        fs::remove_dir_all(staging)?;
    }
    fs::create_dir_all(staging)?;
    fs::write(staging.join("session.tar"), archive)?;
    let mut tar = command(&wsl.tar);
    tar.current_dir(staging).args(["-xf", "session.tar"]);
    run(tar)
        .map(drop)
        .ok_or_else(|| std::io::Error::other("unpacking failed"))
}

/// After a sign-out: removes the copy left in WSL, so nothing brings the account back.
pub fn forget(wsl: &Wsl, data_dir: &Path) {
    if !data_dir.join(USED_WSL).exists() {
        return;
    }
    mark_done(data_dir);
    // Left behind only if the app was killed while copying.
    let _ = fs::remove_dir_all(data_dir.join(STAGING));
    let session = format!("{}/session", saved_dir(data_dir));
    for distro in wsl.distros() {
        if wsl.in_home(&distro, &["rm", "-rf", &session]).is_none() {
            log::warn!("a sign-in may be left in WSL ({distro}), in ~/{session}");
        }
    }
}

fn mark_done(data_dir: &Path) {
    if let Err(e) = fs::create_dir_all(data_dir).and_then(|()| fs::write(data_dir.join(DONE), "1"))
    {
        log::warn!("could not record that the WSL sign-in was handled: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for wsl.exe whose one distribution has its home in `home`.
    fn fake_wsl(dir: &Path, home: &Path) -> Wsl {
        let home = home.display();
        #[cfg(unix)]
        let (name, script, tar) = (
            "wsl",
            format!(
                "#!/bin/sh\nif [ \"$1\" = -l ]; then echo docker-desktop; echo Ubuntu; exit; fi\n\
                 [ \"$2\" = Ubuntu ] || exit 1\nshift 5\ncd '{home}' && exec \"$@\"\n"
            ),
            PathBuf::from("tar"),
        );
        #[cfg(windows)]
        let (name, script, tar) = (
            "wsl.cmd",
            format!(
                "@echo off\r\nif \"%1\"==\"-l\" (echo Ubuntu& exit /b 0)\r\nset \"a=%*\"\r\n\
                 set \"a=%a:*-e =%\"\r\ncd /d \"{home}\"\r\n%a%\r\n"
            ),
            Wsl::system().tar,
        );
        let program = dir.join(name);
        fs::write(&program, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Wsl { program, tar }
    }

    #[test]
    fn a_sign_in_saved_in_wsl_is_copied_once_and_forgotten_on_sign_out() {
        let root = std::env::temp_dir().join(format!("am-wsl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (home, data) = (root.join("home"), root.join("data"));
        let old = home.join(saved_dir(&data)).join("session");
        fs::create_dir_all(old.join("mpl_db")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(old.join("mpl_db").join("cookies"), [0u8, 10, 13, 255]).unwrap();
        fs::write(old.join("MUSIC_TOKEN"), "token\n").unwrap();
        fs::write(old.join("session.lock"), "").unwrap();
        let wsl = fake_wsl(&root, &home);
        let session = data.join("session");

        // Never ran in WSL: nothing is looked for.
        import(&wsl, &data);
        assert!(!session.exists());

        fs::write(data.join(USED_WSL), "").unwrap();
        import(&wsl, &data);
        assert_eq!(
            fs::read(session.join("mpl_db").join("cookies")).unwrap(),
            [0u8, 10, 13, 255]
        );
        assert!(session.join("MUSIC_TOKEN").is_file());
        assert!(!session.join("session.lock").exists());
        assert!(!data.join("wsl-import").exists());

        // Signed out here: the next start must not bring the old account back.
        fs::remove_dir_all(&session).unwrap();
        import(&wsl, &data);
        assert!(!session.exists());

        fs::create_dir_all(data.join(STAGING).join("session")).unwrap();
        forget(&wsl, &data);
        assert!(!data.join(STAGING).exists());
        #[cfg(unix)]
        assert!(!old.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
