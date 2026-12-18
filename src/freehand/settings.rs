//! FreeHand hook registration and removal on Unix.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{home, EVENTS};

// Older versions wrote an unmarked list. Only modify a file that has our
// versioned key, even when BROGLOW_HOME is a shared directory.
const REGISTRY: &str = "freehand-hooks.json";

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    #[serde(rename = "broglow_freehand_v1")]
    profiles: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
}

impl Registry {
    fn load(path: &Path) -> anyhow::Result<Self> {
        anyhow::ensure!(!path.is_symlink(), "Unexpected FreeHand registry symlink");
        anyhow::ensure!(
            !path.try_exists()? || path.is_file(),
            "Expected a FreeHand registry file"
        );
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        // Serde also accepts positional arrays for structs. Require the
        // literal ownership key before allowing a rewrite or removal.
        let value: Value = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(value.is_object(), "Unrecognized FreeHand hook registry");
        let registry: Self =
            serde_json::from_value(value).context("Invalid FreeHand hook registry")?;
        anyhow::ensure!(
            registry
                .profiles
                .iter()
                .all(|(dir, targets)| dir.is_absolute() && targets.iter().all(|p| p.is_absolute())),
            "Invalid FreeHand registration path"
        );
        Ok(registry)
    }

    fn save(&self, path: &Path) -> anyhow::Result<()> {
        if self.profiles.is_empty() {
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
            return Ok(());
        }
        write_private(path, &serde_json::to_vec(self)?)
    }
}

pub fn registered() -> bool {
    crate::config::data_dir().join(REGISTRY).is_file()
}

pub fn install(include_current: bool) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let _guard = crate::config::acquire_config_lock()?;
    let path = crate::config::data_dir().join(REGISTRY);
    let mut registry = Registry::load(&path)?;
    let mut failures = Vec::new();
    let current = if include_current {
        match register_current(&exe, &path, &mut registry) {
            Ok(target) => Some(target),
            Err(error) => {
                failures.push(format!("{error:#}"));
                None
            }
        }
    } else {
        None
    };
    // A Homebrew upgrade can retire the old executable. Refresh only
    // existing managed commands, even if the tray has no FREEHAND_HOME.
    let homes: BTreeSet<_> = registry.profiles.keys().cloned().collect();
    for dir in &homes {
        let change = Change::Refresh(&exe);
        if let Err(error) = edit_profile(
            dir,
            &mut registry,
            &path,
            &homes,
            change,
            current.as_deref(),
        ) {
            failures.push(format!("{}: {error:#}", dir.display()));
        }
    }
    anyhow::ensure!(failures.is_empty(), "{}", failures.join(", "));
    Ok(())
}

fn register_current(exe: &Path, path: &Path, registry: &mut Registry) -> anyhow::Result<PathBuf> {
    let profile = home().context("No FreeHand home")?;
    let dir = std::path::absolute(&profile)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let _lock = settings_lock(&dir)?;
    let target = settings_path(&dir)?;
    let _shared = lock_aliases(&dir, &target, registry.profiles.keys())?;
    let change = settings_change(&profile, &target, Change::Install(exe))?;
    // Validate first, then make the location recoverable before enabling the
    // hook. Keep every resolved target, even after FreeHand replaces a link.
    // Keep the physical home as well: both the directory and config.json
    // can be symlinks, and the settings lock belongs to the home.
    let mut added = Vec::new();
    for location in [dir.clone(), dir.canonicalize()?] {
        if registry
            .profiles
            .entry(location.clone())
            .or_default()
            .insert(target.clone())
        {
            added.push(location);
        }
    }
    if !added.is_empty() {
        registry.save(path)?;
    }
    if let Some(data) = change {
        if let Err(error) = write_private(&target, &data) {
            for location in &added {
                let targets = registry.profiles.get_mut(location).unwrap();
                targets.remove(&target);
                if targets.is_empty() {
                    registry.profiles.remove(location);
                }
            }
            if !added.is_empty() {
                registry.save(path)?;
            }
            return Err(error);
        }
    }
    println!(
        "Registered FreeHand hooks in {}",
        dir.join("config.json").display()
    );
    Ok(target)
}

pub fn uninstall() -> anyhow::Result<()> {
    let data = crate::config::data_dir();
    let mut homes = BTreeSet::new();
    let mut failures = Vec::new();
    if let Some(dir) = home() {
        homes.insert(std::path::absolute(dir)?);
    }
    homes.extend(dirs::home_dir().map(|p| p.join(".freehand")));
    if !data.try_exists()? {
        let mut managed = false;
        for dir in &homes {
            let config = dir.join("config.json");
            if config.is_file() && has_managed_hook(&config)? {
                managed = true;
                break;
            }
        }
        if !managed {
            return Ok(());
        }
    }
    let _guard = crate::config::acquire_config_lock()?;
    let path = data.join(REGISTRY);
    let mut registry = Registry::load(&path)?;
    // Treat the old unmarked list as hints only. It may belong to another
    // program, or contain profiles from an unsuccessful setup.
    let legacy_path = data.join("freehand-homes.json");
    if legacy_path.is_file() && !legacy_path.is_symlink() {
        match fs::read(&legacy_path) {
            Ok(bytes) => {
                if let Ok(legacy) = serde_json::from_slice::<Vec<PathBuf>>(&bytes) {
                    homes.extend(legacy.into_iter().filter(|p| p.is_absolute()));
                }
            }
            Err(error) => failures.push(format!("{}: {error}", legacy_path.display())),
        }
    }
    homes.extend(registry.profiles.keys().cloned());
    for dir in &homes {
        if !registry.profiles.contains_key(dir) {
            // Remember a verified legacy installation if its lock is busy
            // and the next retry runs without the original override.
            let config = dir.join("config.json");
            if !config.is_file() {
                continue;
            }
            match has_managed_hook(&config)
                .and_then(|owned| owned.then(|| settings_path(dir)).transpose())
            {
                Ok(Some(target)) => {
                    registry
                        .profiles
                        .insert(dir.clone(), BTreeSet::from([target]));
                }
                Ok(None) => continue,
                Err(error) => {
                    failures.push(format!("{}: {error:#}", dir.display()));
                    continue;
                }
            }
        }
        match edit_profile(dir, &mut registry, &path, &homes, Change::Remove, None) {
            Ok(()) => {
                registry.profiles.remove(dir);
            }
            Err(error) => failures.push(format!("{}: {error:#}", dir.display())),
        }
    }
    registry.save(&path)?;
    anyhow::ensure!(
        failures.is_empty(),
        "Removing FreeHand hooks from {}",
        failures.join(", ")
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum Change<'a> {
    Install(&'a Path),
    Refresh(&'a Path),
    Remove,
}

fn edit_profile(
    dir: &Path,
    registry: &mut Registry,
    registry_path: &Path,
    homes: &BTreeSet<PathBuf>,
    change: Change<'_>,
    skip: Option<&Path>,
) -> anyhow::Result<()> {
    let _lock = dir.is_dir().then(|| settings_lock(dir)).transpose()?;
    let mut targets = registry.profiles[dir].clone();
    if dir.join("config.json").try_exists()? {
        targets.insert(settings_path(dir)?);
    }
    targets.retain(|p| Some(p.as_path()) != skip);
    let mut failures = Vec::new();
    for target in targets {
        let mut edit = || -> anyhow::Result<()> {
            // Do not follow a new link at a previously resolved target.
            if !target.try_exists()? || target.is_symlink() {
                return Ok(());
            }
            let _shared = lock_aliases(dir, &target, homes.iter())?;
            let bytes = settings_change(dir, &target, change)?;
            // A refresh may find a new symlink target containing existing
            // managed hooks. Save it before writing, even if the link moves again.
            if matches!(change, Change::Refresh(_))
                && !registry.profiles[dir].contains(&target)
                && (bytes.is_some() || has_managed_hook(&target)?)
            {
                registry
                    .profiles
                    .get_mut(dir)
                    .unwrap()
                    .insert(target.clone());
                registry.save(registry_path)?;
            }
            if let Some(bytes) = bytes {
                write_private(&target, &bytes)?;
            }
            Ok(())
        };
        if let Err(error) = edit() {
            failures.push(format!("{}: {error:#}", target.display()));
        }
    }
    anyhow::ensure!(failures.is_empty(), "{}", failures.join(", "));
    Ok(())
}

// A profile can be relinked between path resolution and the read. Check the
// opened descriptor so a pipe cannot stall registration or removal.
fn read_settings(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "Expected a regular FreeHand settings file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn has_managed_hook(path: &Path) -> anyhow::Result<bool> {
    let Ok(root) = serde_json::from_slice::<Value>(&read_settings(path)?) else {
        return Ok(false);
    };
    Ok(EVENTS.iter().any(|event| {
        let hook = &root["hooks"][event];
        managed(hook).is_some()
            || hook
                .as_array()
                .is_some_and(|list| list.iter().any(|v| managed(v).is_some()))
    }))
}

// FreeHand uses shell=True on Unix. exec leaves the FreeHand process as the
// hook's direct parent, including for a server or a headless run without a tty.
// A suffix in our shell comment lets uninstall restore a pre-existing
// single command or empty list without changing the shape of other hooks.
const SINGLE: &str = " (single)";
const EMPTY: &str = " (empty)";
const EMPTY_HOOKS: &str = " (empty hooks)";

// FreeHand executes hooks from the project directory. Keep an absolute
// runtime override (shared settings) and the user's default when unset.
// Relative overrides need the location resolved during setup.
const FREEHAND: &str = r#"case "$FREEHAND_HOME" in /*|"") ;; *) export FREEHAND_HOME="#;
const BROGLOW: &str = r#"case "$BROGLOW_HOME" in /*|"") ;; *) export BROGLOW_HOME="#;
const END_CASE: &str = " ;; esac; ";
const RELATIVE_PROFILE: &str = r#"/"$FREEHAND_HOME""#;

fn quote(path: &Path) -> anyhow::Result<String> {
    Ok(path
        .to_str()
        .context("FreeHand needs UTF-8 paths")?
        .replace('\'', "'\\''"))
}

fn command(dir: &Path, exe: &Path, shape: &str, relative: Option<&str>) -> anyhow::Result<String> {
    let data = std::path::absolute(crate::config::data_dir())?;
    // An absolute install sharing this file must not discard the base
    // recorded by a previous relative install.
    let profile = if dir.is_relative() {
        format!("'{}'{RELATIVE_PROFILE}", quote(&std::env::current_dir()?)?)
    } else if let Some(base) = relative {
        format!("{base}{RELATIVE_PROFILE}")
    } else {
        format!("'{}'", quote(dir)?)
    };
    Ok(format!(
        "{FREEHAND}{profile}{END_CASE}{BROGLOW}'{}'{END_CASE}exec '{}' freehand-hook # managed by broglow{shape}",
        quote(&data)?, quote(exe)?
    ))
}

// Consume exactly one absolute, single-quoted shell word, including our
// apostrophe escape. A pipeline or second command with the marker is foreign.
fn after_path(input: &str) -> Option<&str> {
    let mut rest = input.strip_prefix("'/")?;
    loop {
        let (_, tail) = rest.split_once('\'')?;
        match tail.strip_prefix("\\''") {
            Some(more) => rest = more,
            None => return Some(tail),
        }
    }
}

struct Managed<'a> {
    environment: &'a str,
    relative_base: Option<&'a str>,
    shape: &'static str,
}

fn managed(entry: &Value) -> Option<Managed<'_>> {
    let full = entry
        .as_str()
        .or_else(|| entry.get("command")?.as_str())?
        .trim();
    let mut cmd = full;
    let mut relative_base = None;
    if let Some(profile) = cmd.strip_prefix(FREEHAND) {
        let rest = after_path(profile)?;
        let rest = if let Some(tail) = rest.strip_prefix(RELATIVE_PROFILE) {
            relative_base = Some(&profile[..profile.len() - rest.len()]);
            tail
        } else {
            rest
        };
        let rest = rest.strip_prefix(END_CASE)?.strip_prefix(BROGLOW)?;
        cmd = after_path(rest)?.strip_prefix(END_CASE)?;
    } else if let Some(rest) = cmd.strip_prefix("FREEHAND_HOME=") {
        // Also recognize both older forms, with and without a pinned home.
        cmd = after_path(rest)?.strip_prefix(' ')?;
    }
    let suffix = after_path(cmd.strip_prefix("exec ")?)?
        .strip_prefix(" freehand-hook # managed by broglow")?;
    let shape = [SINGLE, EMPTY, EMPTY_HOOKS, ""]
        .into_iter()
        .find(|s| *s == suffix)?;
    Some(Managed {
        environment: &full[..full.len() - cmd.len()],
        relative_base,
        shape,
    })
}

fn replace_command(entry: &mut Value, command: String) {
    if entry.is_object() {
        entry["command"] = Value::String(command);
    } else {
        *entry = Value::String(command);
    }
}

fn settings_path(dir: &Path) -> anyhow::Result<PathBuf> {
    let path = dir.join("config.json");
    match fs::canonicalize(&path) {
        Ok(target) => Ok(target),
        Err(e) if e.kind() == ErrorKind::NotFound && !path.is_symlink() => {
            Ok(dir.canonicalize()?.join("config.json"))
        }
        Err(e) => Err(e.into()),
    }
}

fn settings_lock(dir: &Path) -> anyhow::Result<File> {
    // Cooperate with FreeHand's own settings writer. A busy agent must not
    // stall setup of the other adapters.
    let lock = File::options()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(dir.join("config.lock"))?;
    anyhow::ensure!(
        lock.metadata()?.is_file(),
        "Expected a regular FreeHand settings lock"
    );
    for attempt in 0.. {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if attempt < 25 => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(e).context("FreeHand settings are busy"),
        }
    }
    Ok(lock)
}

// FreeHand locks the profile directory, even when two config.json links
// point to one file. Hold all of that file's locks while editing it.
fn lock_aliases<'a>(
    dir: &Path,
    target: &Path,
    homes: impl Iterator<Item = &'a PathBuf>,
) -> anyhow::Result<Vec<File>> {
    let current = dir.canonicalize().ok();
    let mut aliases = BTreeSet::new();
    // A registered profile symlink may now point elsewhere. Its old
    // config.json is still protected by the original sibling config.lock.
    if let Some(parent) = target.parent().filter(|p| {
        target.file_name().is_some_and(|name| name == "config.json")
            && p.join("config.lock").exists()
            && Some(*p) != current.as_deref()
    }) {
        aliases.insert(parent.to_path_buf());
    }
    for other in homes {
        if other != dir && other.join("config.json").canonicalize().ok().as_deref() == Some(target)
        {
            let other = other.canonicalize()?;
            if Some(&other) != current.as_ref() {
                aliases.insert(other);
            }
        }
    }
    aliases.iter().map(|dir| settings_lock(dir)).collect()
}

fn settings_change(dir: &Path, path: &Path, change: Change<'_>) -> anyhow::Result<Option<Vec<u8>>> {
    let mut root: Value = match read_settings(path) {
        Ok(data) => serde_json::from_slice(&data).context("Invalid FreeHand config.json")?,
        Err(e) if e.kind() == ErrorKind::NotFound && matches!(change, Change::Install(_)) => {
            json!({})
        }
        Err(e) => return Err(e.into()),
    };
    let before = root.clone();
    let root_obj = root
        .as_object_mut()
        .context("Expected a FreeHand settings object")?;
    if !matches!(change, Change::Install(_)) && !root_obj.contains_key("hooks") {
        return Ok(None);
    }
    let mut preserve_hooks = root_obj
        .get("hooks")
        .and_then(Value::as_object)
        .is_some_and(|h| h.is_empty());
    let hooks = root_obj
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Expected a FreeHand hooks object")?;
    let mut removed = false;
    for event in EVENTS {
        if let Change::Refresh(exe) = change {
            let Some(hook) = hooks.get_mut(event) else {
                continue;
            };
            let entries = match hook {
                Value::Array(list) => list.as_mut_slice(),
                single => std::slice::from_mut(single),
            };
            for entry in entries {
                if let Some(old) = managed(entry) {
                    let updated = format!(
                        "{}exec '{}' freehand-hook # managed by broglow{}",
                        old.environment,
                        quote(exe)?,
                        old.shape
                    );
                    replace_command(entry, updated);
                }
            }
            continue;
        }
        // FreeHand accepts a command string, a command object, or a list of either.
        let (mut entries, original) = match hooks.get(event) {
            None => (Vec::new(), if preserve_hooks { EMPTY_HOOKS } else { "" }),
            Some(Value::Array(entries)) => {
                (entries.clone(), if entries.is_empty() { EMPTY } else { "" })
            }
            Some(single @ (Value::Object(_) | Value::String(_))) => (vec![single.clone()], SINGLE),
            Some(_) if !matches!(change, Change::Install(_)) => continue,
            Some(_) => anyhow::bail!("Invalid FreeHand hooks.{event}"),
        };
        let owned = entries
            .iter()
            .find(|entry| managed(entry).is_some())
            .cloned();
        let previous = owned.as_ref().and_then(managed);
        if previous.is_none() && matches!(change, Change::Remove) {
            continue;
        }
        let shape = previous.as_ref().map_or(original, |p| p.shape);
        preserve_hooks |= shape == EMPTY_HOOKS;
        entries.retain(|entry| managed(entry).is_none());
        if let Change::Install(exe) = change {
            let cmd = command(dir, exe, shape, previous.and_then(|p| p.relative_base))?;
            let mut entry = owned.unwrap_or_default();
            replace_command(&mut entry, cmd);
            entries.push(entry);
        } else {
            removed = true;
            if entries.is_empty() && shape != EMPTY {
                hooks.shift_remove(event);
                continue;
            }
            if entries.len() == 1 && shape == SINGLE {
                hooks.insert(event.to_owned(), entries.remove(0));
                continue;
            }
        }
        hooks.insert(event.to_owned(), Value::Array(entries));
    }
    if removed && hooks.is_empty() && !preserve_hooks {
        root_obj.shift_remove("hooks");
    }
    Ok((root != before)
        .then(|| serde_json::to_vec_pretty(&root))
        .transpose()?)
}

// config.json can contain private connection settings.
fn write_private(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let tmp = path.with_file_name(format!(".broglow.{}.tmp", std::process::id()));
    let mut file = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    if let Err(e) = file.write_all(data).and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(tmp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn configure(dir: &Path, exe: Option<&Path>) -> anyhow::Result<()> {
        let _lock = settings_lock(dir)?;
        let target = settings_path(dir)?;
        if let Some(bytes) =
            settings_change(dir, &target, exe.map_or(Change::Remove, Change::Install))?
        {
            write_private(&target, &bytes)?;
        }
        Ok(())
    }

    #[test]
    fn setup_preserves_provider_selection_order_and_pins_the_hook_directory() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("profile ' exec $HOME");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(
            &path,
            r#"{"connections":{"zz":{"model":"first"},"aa":{"model":"other"}},
                "hooks":{"post_turn":["exec '/old/path' freehand-hook # managed by broglow"]}}"#,
        )
        .unwrap();
        let exe = home.path().join("report");
        fs::write(&exe, "#!/bin/sh\nprintf '%s' \"$FREEHAND_HOME\"").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        configure(&dir, Some(&exe)).unwrap();
        let installed = fs::read_to_string(&path).unwrap();
        assert!(installed.find("zz").unwrap() < installed.find("aa").unwrap());
        let settings: Value = serde_json::from_str(&installed).unwrap();
        assert_eq!(settings["hooks"]["post_turn"].as_array().unwrap().len(), 1);
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", settings["hooks"]["post_turn"][0].as_str().unwrap()])
            .env("FREEHAND_HOME", "relative")
            .current_dir(home.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            dir.to_str().unwrap()
        );
        configure(&dir, None).unwrap();
        let after = fs::read_to_string(path).unwrap();
        assert!(after.find("zz").unwrap() < after.find("aa").unwrap());
        assert!(!after.contains("hooks"));
    }

    #[test]
    fn registration_preserves_settings_and_every_foreign_hook_shape() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("settings.json");
        std::os::unix::fs::symlink(&file, home.path().join("config.json")).unwrap();
        let exe = Path::new("/opt/it's $HOME/broglow");
        for start in [
            json!("notify"),
            json!({"command":"notify", "timeout_s":3}),
            json!([]),
            json!(["one", {"command":"two"}]),
        ] {
            let original = json!({"model":"keep","hooks":{
                "pre_bash":"policy", "on_session_start":start,
                "post_turn":["echo freehand-hook", "exec '/a' && '/broglow' freehand-hook # managed by broglow"]
            }});
            fs::write(&file, original.to_string()).unwrap();
            configure(home.path(), None).unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), original.to_string());
            configure(home.path(), Some(Path::new("/old/broglow"))).unwrap();
            configure(home.path(), Some(exe)).unwrap();
            let installed = fs::read(&file).unwrap();
            configure(home.path(), Some(exe)).unwrap();
            assert_eq!(fs::read(&file).unwrap(), installed);
            assert!(home.path().join("config.json").is_symlink());
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            let config: Value = serde_json::from_slice(&installed).unwrap();
            assert_eq!(config["hooks"]["pre_bash"], "policy");
            assert!(config["hooks"].get("post_bash").is_none());
            let commands = config["hooks"]["post_turn"].as_array().unwrap();
            assert_eq!(commands.len(), 3);
            assert!(commands[2].as_str().unwrap().ends_with(
                r#" exec '/opt/it'\''s $HOME/broglow' freehand-hook # managed by broglow"#
            ));
            configure(home.path(), None).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(&file).unwrap()).unwrap(),
                original
            );
        }
    }

    #[test]
    fn wrapped_managed_commands_are_unique_and_large_provider_values_survive() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.json");
        fs::write(&path, r#"{
          "request_extra":{"seed":18446744073709551617},
          "hooks":{
            "on_session_start":"  exec '/v1' freehand-hook # managed by broglow  ",
            "post_turn":[{"command":"  exec '/v1' freehand-hook # managed by broglow  ","timeout_s":3},
                         "exec '/old' freehand-hook # managed by broglow",
                         {"command":"echo 1 && exec '/v1' freehand-hook # managed by broglow"}]
          }
        }"#).unwrap();
        for _ in 0..2 {
            configure(home.path(), Some(Path::new("/v2"))).unwrap();
            let settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                settings["request_extra"]["seed"].to_string(),
                "18446744073709551617"
            );
            let hooks = &settings["hooks"];
            assert_eq!(hooks["on_session_start"].as_array().unwrap().len(), 1);
            assert_eq!(hooks["post_turn"].as_array().unwrap().len(), 2);
            assert_eq!(hooks["post_turn"][1]["timeout_s"], 3);
            assert!(hooks["post_turn"][1]["command"]
                .as_str()
                .unwrap()
                .contains("exec '/v2'"));
        }
        configure(home.path(), None).unwrap();
        let settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            settings["request_extra"]["seed"].to_string(),
            "18446744073709551617"
        );
        assert_eq!(
            settings["hooks"],
            json!({"post_turn":[
                {"command":"echo 1 && exec '/v1' freehand-hook # managed by broglow"}
            ]})
        );
    }

    #[test]
    fn non_regular_settings_locks_are_rejected_without_waiting_for_a_reader() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.lock");
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        assert!(settings_lock(tmp.path()).is_err());
        assert!(has_managed_hook(&path).is_err());
        // Even a FIFO that can be opened for writing is not a lock file.
        let _reader = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap();
        assert!(settings_lock(tmp.path()).is_err());
    }

    #[test]
    fn bad_or_busy_settings_are_never_overwritten() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.json");
        let exe = Some(Path::new("/bin/broglow"));
        for bad in [
            "{",
            "[]",
            r#"{"hooks":[]}"#,
            r#"{"hooks":{"post_turn":42}}"#,
        ] {
            fs::write(&path, bad).unwrap();
            assert!(configure(home.path(), exe).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
        let lock = File::create(home.path().join("config.lock")).unwrap();
        lock.lock().unwrap();
        fs::write(&path, "{}").unwrap();
        assert!(configure(home.path(), exe).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "{}");
    }

    #[test]
    fn isolated_adapter() {
        match std::env::var("BROGLOW_TEST_FREEHAND_INSTALL").as_deref() {
            Ok("install") => install(true).unwrap(),
            Ok("refresh") => install(false).unwrap(),
            Ok("uninstall") => uninstall().unwrap(),
            _ => {}
        }
    }

    fn adapter(home: &Path, operation: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "freehand::settings::tests::isolated_adapter"])
            .env("HOME", home)
            .env("BROGLOW_HOME", "broglow")
            .env_remove("FREEHAND_HOME")
            .env("BROGLOW_TEST_FREEHAND_INSTALL", operation)
            .current_dir(home);
        cmd
    }

    fn run(cmd: &mut std::process::Command) {
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[test]
    fn upgrades_refresh_other_profiles_without_reinstalling_removed_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        run(adapter(home, "install").env("FREEHAND_HOME", "one"));
        let path = home.join("one/config.json");
        let exe = std::env::current_exe().unwrap();
        let installed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let command = installed["hooks"]["post_turn"][0].as_str().unwrap();
        let old = command.replace(&quote(&exe).unwrap(), "/retired/v1");
        for operation in ["install", "refresh"] {
            fs::write(
                &path,
                json!({"hooks":{"post_turn":{"command":old,"timeout_s":4}}}).to_string(),
            )
            .unwrap();
            run(adapter(home, operation).env("FREEHAND_HOME", "two"));
            let updated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                updated,
                json!({"hooks":{"post_turn":{"command":command,"timeout_s":4}}})
            );
        }
        fs::remove_file(&path).unwrap();
        run(&mut adapter(home, "refresh"));
        assert!(!path.exists());
        assert!(!home.join(".freehand").exists());
    }

    #[test]
    fn retargeted_directory_cannot_bypass_the_original_settings_lock() {
        for linked_config in [false, true] {
            check_retargeted_profile(linked_config);
        }
    }

    fn check_retargeted_profile(linked_config: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let alias = home.join("alias");
        fs::create_dir(home.join("old")).unwrap();
        fs::create_dir(home.join("new")).unwrap();
        std::os::unix::fs::symlink("old", &alias).unwrap();
        if linked_config {
            fs::write(home.join("shared.json"), "{}").unwrap();
            std::os::unix::fs::symlink("../shared.json", alias.join("config.json")).unwrap();
        }
        run(adapter(home, "install").env("FREEHAND_HOME", "alias"));
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink("new", &alias).unwrap();
        let lock = File::open(home.join("old/config.lock")).unwrap();
        lock.lock().unwrap();
        let path = home.join("old/config.json");
        assert!(!adapter(home, "uninstall")
            .output()
            .unwrap()
            .status
            .success());
        assert!(fs::read_to_string(&path).unwrap().contains("freehand-hook"));
        drop(lock);
        run(&mut adapter(home, "uninstall"));
        assert!(!fs::read_to_string(path).unwrap().contains("freehand-hook"));
    }

    #[test]
    fn busy_unregistered_profile_is_retried_without_the_override() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir(home.join("legacy")).unwrap();
        let path = home.join("legacy/config.json");
        fs::write(
            &path,
            r#"{"hooks":{"post_turn":"exec '/old' freehand-hook # managed by broglow"}}"#,
        )
        .unwrap();
        let lock = File::create(home.join("legacy/config.lock")).unwrap();
        lock.lock().unwrap();
        assert!(!adapter(home, "uninstall")
            .env("FREEHAND_HOME", "legacy")
            .output()
            .unwrap()
            .status
            .success());
        assert!(home.join("broglow").join(REGISTRY).is_file());
        drop(lock);
        run(&mut adapter(home, "uninstall"));
        assert!(!fs::read_to_string(path).unwrap().contains("freehand-hook"));
        assert!(!home.join("broglow").join(REGISTRY).exists());
    }

    #[test]
    fn uninstall_retries_a_busy_profile_and_cleans_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        for dir in ["busy", "ready"] {
            run(adapter(home, "install").env("FREEHAND_HOME", dir));
        }
        let path = home.join("busy/config.json");
        let lock = File::open(home.join("busy/config.lock")).unwrap();
        lock.lock().unwrap();
        let busy = adapter(home, "uninstall").output().unwrap();
        assert!(!busy.status.success());
        assert!(String::from_utf8_lossy(&busy.stdout).contains("FreeHand settings are busy"));
        assert!(fs::read_to_string(&path).unwrap().contains("freehand-hook"));
        assert!(!fs::read_to_string(home.join("ready/config.json"))
            .unwrap()
            .contains("freehand-hook"));
        drop(lock);
        run(&mut adapter(home, "uninstall"));
        assert!(!fs::read_to_string(path).unwrap().contains("freehand-hook"));
    }

    #[test]
    fn failed_install_does_not_poison_cleanup_or_touch_unowned_records() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir(home.join("broglow")).unwrap();
        let foreign = home.join("broglow/freehand-homes.json");
        fs::write(&foreign, "[]\n").unwrap();
        fs::create_dir(home.join(".freehand")).unwrap();
        let bad = home.join(".freehand/config.json");
        fs::write(&bad, r#"{"hooks":[]}"#).unwrap();
        assert!(!adapter(home, "install").output().unwrap().status.success());
        run(adapter(home, "install").env("FREEHAND_HOME", "good"));
        run(&mut adapter(home, "uninstall"));
        assert!(!fs::read_to_string(home.join("good/config.json"))
            .unwrap()
            .contains("freehand-hook"));
        assert_eq!(fs::read_to_string(bad).unwrap(), r#"{"hooks":[]}"#);
        assert_eq!(fs::read_to_string(foreign).unwrap(), "[]\n");
    }

    #[test]
    fn unrecognized_registry_cannot_authorize_changes_to_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir(home.join("broglow")).unwrap();
        let path = home.join("broglow").join(REGISTRY);
        for value in ["[{}]", r#"{"other_app":[]}"#] {
            fs::write(&path, value).unwrap();
            assert!(!adapter(home, "install").output().unwrap().status.success());
            assert!(!home.join(".freehand/config.json").exists());
            assert!(!adapter(home, "uninstall")
                .output()
                .unwrap()
                .status
                .success());
            assert_eq!(fs::read_to_string(&path).unwrap(), value);
        }
    }

    #[test]
    fn uninstall_also_finds_legacy_hooks_in_default_current_and_recorded_profiles() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        run(adapter(home, "install").env("FREEHAND_HOME", "new"));
        for dir in [".freehand", "current", "old"] {
            fs::create_dir(home.join(dir)).unwrap();
            fs::write(home.join(dir).join("config.json"), json!({"hooks":{"post_turn":["exec '/old/bin' freehand-hook # managed by broglow","keep"]}}).to_string()).unwrap();
        }
        fs::write(
            home.join("broglow/freehand-homes.json"),
            json!([home.join("old")]).to_string(),
        )
        .unwrap();
        run(adapter(home, "uninstall").env("FREEHAND_HOME", "current"));
        for dir in [".freehand", "current", "old"] {
            let path = home.join(dir).join("config.json");
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap(),
                json!({"hooks":{"post_turn":["keep"]}})
            );
        }
        assert!(!fs::read_to_string(home.join("new/config.json"))
            .unwrap()
            .contains("freehand-hook"));
    }

    #[test]
    fn a_refresh_remembers_a_relinked_settings_file_for_uninstall() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let link = home.join("custom/config.json");
        let first = home.join("first.json");
        let middle = home.join("middle.json");
        fs::create_dir(home.join("custom")).unwrap();
        fs::write(&first, "{}").unwrap();
        std::os::unix::fs::symlink(&first, &link).unwrap();
        run(adapter(home, "install").env("FREEHAND_HOME", "custom"));
        let exe = std::env::current_exe().unwrap();
        fs::write(
            &middle,
            fs::read_to_string(&first)
                .unwrap()
                .replace(&quote(&exe).unwrap(), "/old/broglow"),
        )
        .unwrap();
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&middle, &link).unwrap();
        run(&mut adapter(home, "refresh"));
        assert!(fs::read_to_string(&middle)
            .unwrap()
            .contains(&quote(&exe).unwrap()));
        fs::remove_file(&link).unwrap();
        fs::write(&link, "{}").unwrap();
        run(&mut adapter(home, "uninstall"));
        assert!(!has_managed_hook(&first).unwrap());
        assert!(!has_managed_hook(&middle).unwrap());
    }

    #[test]
    fn replaces_a_settings_link_without_stranding_hooks_in_dotfiles() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let target = home.join("settings.json");
        let path = home.join("custom/config.json");
        fs::write(&target, r#"{"hooks":{},"model":"first"}"#).unwrap();
        fs::create_dir(home.join("custom")).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        run(adapter(home, "install").env("FREEHAND_HOME", "custom"));
        // FreeHand's save_setting replaces the symlink with a regular file.
        fs::copy(&target, home.join("saved")).unwrap();
        fs::rename(home.join("saved"), &path).unwrap();
        run(adapter(home, "install").env("FREEHAND_HOME", "custom"));
        run(&mut adapter(home, "uninstall"));
        for file in [target, path] {
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap(),
                json!({"hooks":{},"model":"first"})
            );
        }
    }

    #[test]
    fn shared_settings_honor_absolute_runtime_homes_and_pin_relative_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let target = home.join("settings.json");
        fs::write(&target, "{}").unwrap();
        for dir in ["one", "two"] {
            fs::create_dir(home.join(dir)).unwrap();
            std::os::unix::fs::symlink(&target, home.join(dir).join("config.json")).unwrap();
            run(adapter(&home, "install").env("FREEHAND_HOME", dir));
        }
        run(adapter(&home, "install").env("FREEHAND_HOME", home.join("two")));
        let project = home.join("project");
        fs::create_dir(&project).unwrap();
        let report = home.join("report");
        fs::write(
            &report,
            "#!/bin/sh\nprintf '%s\\n%s' \"$FREEHAND_HOME\" \"$BROGLOW_HOME\"",
        )
        .unwrap();
        fs::set_permissions(&report, fs::Permissions::from_mode(0o700)).unwrap();
        let settings: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        let command = settings["hooks"]["post_turn"][0].as_str().unwrap().replace(
            std::env::current_exe().unwrap().to_str().unwrap(),
            report.to_str().unwrap(),
        );
        let probe = |freehand: &Path, broglow: &Path| {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &command])
                .current_dir(&project)
                .env("FREEHAND_HOME", freehand)
                .env("BROGLOW_HOME", broglow)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(
            probe(&home.join("one"), &home.join("other")),
            format!("{}/one\n{}/other", home.display(), home.display())
        );
        assert_eq!(
            probe(Path::new("two"), Path::new("broglow")),
            format!("{}/two\n{}/broglow", home.display(), home.display())
        );
        assert_eq!(
            probe(Path::new("one"), Path::new("broglow")),
            format!("{}/one\n{}/broglow", home.display(), home.display())
        );
        assert_eq!(probe(Path::new(""), Path::new("")), "\n");

        // The second alias must not let uninstall write around the first
        // profile's lock, even though its own config.lock is available.
        let lock = File::open(home.join("one/config.lock")).unwrap();
        lock.lock().unwrap();
        assert!(!adapter(&home, "uninstall")
            .output()
            .unwrap()
            .status
            .success());
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&target).unwrap()).unwrap(),
            settings
        );
        drop(lock);
        run(&mut adapter(&home, "uninstall"));
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&target).unwrap()).unwrap(),
            json!({})
        );
    }
}
