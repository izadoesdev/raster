use crate::CheckUpdates;
use gpui::App;
use std::{
    ffi::OsStr,
    fs,
    path::Path,
    process::{Command, Stdio},
};

const BREW: &str = "/opt/homebrew/bin/brew";
const TAP: &str = "izadoesdev/tap";

unsafe extern "C" {
    fn raster_updates_init(managed: bool);
    fn raster_check_updates();
    fn raster_update_queued() -> bool;
}

// A locally built copy can have the same bundle ID as the app installed by Homebrew.
fn managed_by_brew(room: &Path, executable: &Path) -> bool {
    let Ok(bytes) = fs::read(room.join(".metadata/INSTALL_RECEIPT.json")) else {
        return false;
    };
    let Ok(receipt) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let source = &receipt["source"];
    let Some(version) = source["version"].as_str() else {
        return false;
    };
    source["tap"] == TAP
        && Path::new(version).file_name() == Some(OsStr::new(version))
        && room
            .join(version)
            .join("Raster.app/Contents/MacOS/Raster")
            .canonicalize()
            .is_ok_and(|path| path == executable)
}

fn managed() -> bool {
    Path::new(BREW).is_file()
        && std::env::current_exe()
            .is_ok_and(|exe| managed_by_brew(Path::new("/opt/homebrew/Caskroom/raster"), &exe))
}

fn upgrade() -> Command {
    let mut command = Command::new(BREW);
    command
        .args([
            "upgrade",
            "--cask",
            "--no-quit",
            "--no-ask",
            "--require-sha",
            &format!("{TAP}/raster"),
        ])
        .env("HOMEBREW_NO_INSTALL_CLEANUP", "1")
        .env("HOMEBREW_NO_INSTALLED_DEPENDENTS_CHECK", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    command
}

pub fn init(cx: &mut App) {
    unsafe { raster_updates_init(managed()) };
    cx.on_action(|_: &CheckUpdates, _| unsafe { raster_check_updates() });
    cx.on_app_quit(|_| {
        if unsafe { raster_update_queued() }
            && managed()
            && let Err(error) = upgrade().spawn()
        {
            eprintln!("Could not start the Raster update: {error}");
        }
        std::future::ready(())
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_installed_bundle_from_our_tap_can_upgrade() {
        let room = std::env::temp_dir().join(format!("raster-brew-{}", std::process::id()));
        fs::create_dir(&room).unwrap();
        let app = room.join("1.0.0/Raster.app/Contents/MacOS");
        fs::create_dir_all(&app).unwrap();
        let exe = app.join("Raster");
        fs::write(&exe, []).unwrap();
        let exe = exe.canonicalize().unwrap();
        assert!(!managed_by_brew(&room, &exe));
        fs::create_dir(room.join(".metadata")).unwrap();
        let receipt = room.join(".metadata/INSTALL_RECEIPT.json");
        for tap in ["other/tap", TAP] {
            let data = serde_json::json!({"source": {"version":"1.0.0", "tap":tap}});
            fs::write(&receipt, data.to_string()).unwrap();
            assert_eq!(managed_by_brew(&room, &exe), tap == TAP);
            assert!(!managed_by_brew(&room, &std::env::current_exe().unwrap()));
        }
        fs::remove_dir_all(room).unwrap();
    }
}
