use crate::activate::{ActivateError, Step, Wanted};
use crate::backup;
use crate::build::{Output, Report};
use crate::env::Env;
use crate::init::runit::Runit;
use crate::init::{InitBackend, Scope};
use crate::inputs::hash_bytes;
use crate::runner::{Runner, as_root};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

// services by scope and name
pub type Services = BTreeSet<(Scope, String)>;

// what maw has copied as root, with content hashes, and the services it enabled
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub copied: BTreeMap<PathBuf, String>,
    #[serde(default)]
    pub services: Services,
}

// the record an activation that skipped every root step leaves: root files and system services as they were
pub fn keep_root(record: &Record, services: Services) -> Record {
    let system = record.services.iter().filter(|(scope, _)| *scope == Scope::System).cloned();
    Record { copied: record.copied.clone(), services: services.into_iter().filter(|(scope, _)| *scope == Scope::User).chain(system).collect() }
}

// root files to copy or delete, and the record of copies they leave behind; linked is every destination now wanted as a link
pub fn plan_copies(record: &Record, copies: &[Wanted], linked: &HashSet<&PathBuf>, force: bool) -> (Vec<Step>, BTreeMap<PathBuf, String>) {
    let wanted: HashSet<&PathBuf> = copies.iter().map(|file| &file.destination).collect();
    let live_hash = |path: &Path| fs::read(path).ok().map(|bytes| hash_bytes(&bytes));

    // copies no longer wanted are deleted, unless someone changed them since or a link takes their place
    let deletes = record
        .copied
        .iter()
        .filter(|(destination, hash)| !wanted.contains(destination) && !linked.contains(destination) && live_hash(destination).as_ref() == Some(*hash))
        .map(|(destination, _)| Step::Delete { destination: destination.clone() });

    let decisions: Vec<(Option<Step>, &Wanted)> = copies.iter().map(|file| (decide_copy(record.copied.get(&file.destination), file, force), file)).collect();

    // edited copies keep their old record so they stay drifted until forced
    let copied = decisions
        .iter()
        .filter_map(|(step, file)| match step {
            Some(Step::Edited { .. }) => Some((file.destination.clone(), record.copied.get(&file.destination)?.clone())),
            _ => Some((file.destination.clone(), file.hash.clone())),
        })
        .collect();
    (deletes.chain(decisions.into_iter().filter_map(|(step, _)| step)).collect(), copied)
}

// a root file is copied when missing, a link (a file that used to be linked), or still what maw last put there; anything
// else is drift or needs a backup
fn decide_copy(previous: Option<&String>, file: &Wanted, force: bool) -> Option<Step> {
    let destination = file.destination.clone();
    let metadata = fs::symlink_metadata(&file.destination).ok();
    let live = fs::read(&file.destination).ok().map(|bytes| hash_bytes(&bytes));

    if metadata.as_ref().is_none_or(|metadata| metadata.file_type().is_symlink()) {
        Some(Step::Copy { destination, backup: false })
    } else if live.as_ref() == Some(&file.hash) {
        None
    } else if live.is_some() && live.as_ref() == previous {
        Some(Step::Copy { destination, backup: false })
    } else if previous.is_some() && !force {
        Some(Step::Edited { destination })
    } else {
        Some(Step::Copy { destination, backup: true })
    }
}

// every service that should be enabled: maw.nix's lists plus module services left enabled
pub fn declared_services(build: &Report) -> Services {
    let listed = build.state.services.iter().flat_map(|(scope, names)| names.iter().map(|name| (Scope::parse(scope), name.clone())));
    let defined = build.outputs.iter().filter_map(|output| output.service.as_ref()).filter(|service| service.enable);
    listed.chain(defined.map(|service| (service.scope, service.name.clone()))).collect()
}

// services to enable, disable, purge, and restart, and the set maw has enabled afterwards; placed is every file maw put down
// last time, and installing whether packages go in first (a package can bring a service's definition)
pub fn plan_services(env: &Env, build: &Report, record: &Record, changed: &HashSet<PathBuf>, placed: &HashSet<PathBuf>, installing: bool) -> Result<(Vec<Step>, Services), ActivateError> {
    let declared = declared_services(build);
    let is_enabled = |(scope, name): &(Scope, String)| fs::symlink_metadata(Runit.enabled_link(env, *scope, name)).is_ok();

    // a declared service needs a definition, already on disk, about to be written, or perhaps from a package being installed
    let undefined = declared.iter().find(|(scope, name)| !Runit.definition(env, *scope, name).exists() && rendered(build, *scope, name).next().is_none());
    if let Some((scope, name)) = undefined.filter(|_| !installing) {
        return Err(ActivateError::UnknownService { scope: *scope, name: name.clone() });
    }

    let step = |make: fn(Scope, String) -> Step| move |(scope, name): &(Scope, String)| make(*scope, name.clone());
    let dropped: Vec<&(Scope, String)> = record.services.difference(&declared).collect();
    let disables = dropped.iter().copied().filter(|service| is_enabled(service)).map(step(|scope, name| Step::Disable { scope, name }));

    // a dropped service maw generated (it placed the run script) leaves only runit's state behind, so its dir goes too;
    // stock ones stay, even with config files maw placed in them
    let wrote = |(scope, name): &(Scope, String)| {
        let definition = Runit.definition(env, *scope, name);
        rendered(build, *scope, name).next().is_none() && placed.contains(&definition.join("run")) && definition.exists()
    };
    let purges = dropped.iter().copied().filter(|service| wrote(service)).map(step(|scope, name| Step::Purge { scope, name }));
    let enables = declared.iter().filter(|service| !is_enabled(service)).map(step(|scope, name| Step::Enable { scope, name }));

    // running services whose files change get restarted; newly enabled ones start on their own
    let restarts = declared
        .iter()
        .filter(|service| is_enabled(service) && rendered(build, service.0, &service.1).any(|output| changed.contains(&output.destination)))
        .map(step(|scope, name| Step::Restart { scope, name }));

    let steps = disables.chain(purges).chain(enables).chain(restarts).collect();
    Ok((steps, declared))
}

// the files a service is made of
fn rendered<'b>(build: &'b Report, scope: Scope, name: &'b str) -> impl Iterator<Item = &'b Output> + 'b {
    build.outputs.iter().filter(move |output| output.service.as_ref().is_some_and(|service| service.scope == scope && service.name == name))
}

// carries out root copies and service changes, in step order; returns the backups made
pub fn apply(env: &Env, runner: &dyn Runner, steps: &[Step], copies: &[Wanted]) -> Result<Vec<(PathBuf, PathBuf)>, ActivateError> {
    let sources: BTreeMap<&PathBuf, &PathBuf> = copies.iter().map(|file| (&file.destination, &file.source)).collect();
    let root = |program: &str, args: &[&Path]| {
        let args: Vec<String> = args.iter().map(|arg| arg.display().to_string()).collect();
        as_root(runner, &env.sysroot, program, &args)
    };

    // each step yields the backup it made, if any
    let backups = steps
        .iter()
        .map(|step| -> Result<Option<(PathBuf, PathBuf)>, ActivateError> {
            match step {
                Step::Copy { destination, backup } => {
                    let saved = backup.then(|| backup_as_root(env, runner, destination)).transpose()?;
                    copy_as_root(env, runner, sources[destination], destination)?;
                    Ok(saved.map(|saved| (destination.clone(), saved)))
                }
                Step::Delete { destination } => root("rm", &[Path::new("-f"), destination]).map(|_| None).map_err(Into::into),
                Step::Enable { scope, name } => enable(env, runner, *scope, name).map(|_| None),
                Step::Disable { scope, name } => disable(env, runner, *scope, name).map(|_| None),
                Step::Purge { scope, name } => purge(env, runner, *scope, name).map(|_| None),
                _ => Ok(None),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(backups.into_iter().flatten().collect())
}

// restarts the services whose files changed; one that doesn't come back up is returned rather than failing the activation
pub fn restart(env: &Env, runner: &dyn Runner, steps: &[Step]) -> Vec<(Scope, String)> {
    let restarts = steps.iter().filter_map(|step| match step {
        Step::Restart { scope, name } => Some((*scope, name.clone())),
        _ => None,
    });
    restarts.filter(|(scope, name)| Runit.control(env, runner, *scope, name, "restart").is_err()).collect()
}

// saves a root file into the backup mirror (which the user owns) with cp -p; returns where it went
fn backup_as_root(env: &Env, runner: &dyn Runner, path: &Path) -> Result<PathBuf, ActivateError> {
    let target = backup::next_target(env, path);
    fs::create_dir_all(target.parent().unwrap()).map_err(|source| ActivateError::Io { path: target.clone(), source })?;
    as_root(runner, &env.sysroot, "cp", &["-p".into(), path.display().to_string(), target.display().to_string()])?;
    Ok(target)
}

// installs a file as root with its source's mode, creating parent dirs
fn copy_as_root(env: &Env, runner: &dyn Runner, source: &Path, destination: &Path) -> Result<(), ActivateError> {
    let mode = fs::metadata(source).map_err(|error| ActivateError::Io { path: source.into(), source: error })?.permissions().mode() & 0o777;
    let args = ["-D".to_string(), "-m".into(), format!("{mode:o}"), source.display().to_string(), destination.display().to_string()];
    Ok(as_root(runner, &env.sysroot, "install", &args)?)
}

// deletes a service's definition dir: as root for system services, directly for user ones
fn purge(env: &Env, runner: &dyn Runner, scope: Scope, name: &str) -> Result<(), ActivateError> {
    let definition = Runit.definition(env, scope, name);
    match scope {
        Scope::System => Ok(as_root(runner, &env.sysroot, "rm", &["-rf".into(), definition.display().to_string()])?),
        Scope::User => fs::remove_dir_all(&definition).map_err(|source| ActivateError::Io { path: definition, source }),
    }
}

// links a service into the supervised dir: as root for system services, directly for user ones
fn enable(env: &Env, runner: &dyn Runner, scope: Scope, name: &str) -> Result<(), ActivateError> {
    let (definition, link) = (Runit.definition(env, scope, name), Runit.enabled_link(env, scope, name));
    let io = |source| ActivateError::Io { path: link.clone(), source };
    match scope {
        Scope::System => {
            // /var/service always exists on void; a fresh scratch root needs it made
            let parent = link.parent().unwrap();
            if !parent.exists() {
                as_root(runner, &env.sysroot, "mkdir", &["-p".into(), parent.display().to_string()])?;
            }
            Ok(as_root(runner, &env.sysroot, "ln", &["-s".into(), definition.display().to_string(), link.display().to_string()])?)
        }
        Scope::User => {
            fs::create_dir_all(link.parent().unwrap()).map_err(io)?;
            symlink(&definition, &link).map_err(io)
        }
    }
}

// stops a service, then removes its link; a service that won't stop is unlinked anyway, and runit stops it
pub fn disable(env: &Env, runner: &dyn Runner, scope: Scope, name: &str) -> Result<(), ActivateError> {
    let _ = Runit.control(env, runner, scope, name, "down");
    let link = Runit.enabled_link(env, scope, name);
    match scope {
        Scope::System => Ok(as_root(runner, &env.sysroot, "rm", &[link.display().to_string()])?),
        Scope::User => fs::remove_file(&link).map_err(|source| ActivateError::Io { path: link, source }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activate::{Activation, Ask, Options, Step, activate};
    use crate::init::Scope;
    use crate::testing::{Fixture, fixture, write};
    use std::fs;
    use std::path::PathBuf;

    struct Nobody;

    impl Ask for Nobody {
        fn ask(&self, _: &str) -> Option<String> {
            None
        }
    }

    fn run(fixture: &Fixture, force: bool) -> Activation {
        activate(&fixture.env, &fixture.runner, &fixture.repo, &Nobody, Options { force, ..Options::default() }).unwrap()
    }

    fn greetd(fixture: &Fixture) -> PathBuf {
        fixture.env.sysroot.join("etc/greetd/config.toml")
    }

    fn sv_calls(fixture: &Fixture) -> Vec<String> {
        fixture.runner.calls.borrow().iter().filter(|call| call.starts_with("sv ")).cloned().collect()
    }

    fn set_services(fixture: &Fixture, system: &str) {
        let text = format!("{{\n  packages = {{ }};\n  services = {{\n    system = [ {system} ];\n  }};\n  paths = {{ }};\n}}\n");
        fs::write(fixture.repo.maw_file(), text).unwrap();
    }


    fn wanted_copy(destination: &Path, hash: &str) -> Wanted {
        Wanted { destination: destination.into(), source: "/src".into(), hash: hash.into(), root: true, secret: None }
    }

    #[test]
    fn a_link_where_a_copy_goes_is_replaced_and_a_copy_where_a_link_goes_isnt_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("etc/x.conf");
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(dir.path().join("target"), "same\n").unwrap();
        symlink(dir.path().join("target"), &destination).unwrap();

        // the old link reads the same content, but it's a link, so the copy still goes in
        let hash = hash_bytes(b"same\n");
        assert_eq!(decide_copy(None, &wanted_copy(&destination, &hash), false), Some(Step::Copy { destination: destination.clone(), backup: false }));

        // a copy maw made that's now wanted as a link isn't deleted out from under the link
        let record = Record { copied: BTreeMap::from([(destination.clone(), hash)]), ..Record::default() };
        let linked = HashSet::from([&destination]);
        assert!(plan_copies(&record, &[], &linked, false).0.is_empty());
    }

    #[test]
    fn only_services_maw_generated_are_purged() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::new(&dir.path().join("home"), &dir.path().join("root"), Path::new("/s"));
        let definition = Runit.definition(&env, Scope::System, "sshd");
        fs::create_dir_all(&definition).unwrap();
        let record = Record { services: Services::from([(Scope::System, "sshd".to_string())]), ..Record::default() };
        let plan = |placed: HashSet<PathBuf>| plan_services(&env, &Report::default(), &record, &HashSet::new(), &placed, false).unwrap().0;

        // a stock service where maw only placed a config file keeps its dir; one whose run maw wrote goes
        assert!(plan(HashSet::from([definition.join("conf")])).is_empty());
        assert_eq!(plan(HashSet::from([definition.join("run")])), [Step::Purge { scope: Scope::System, name: "sshd".into() }]);
    }

    #[test]
    fn an_undefined_service_waits_for_packages_being_installed() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::new(&dir.path().join("home"), &dir.path().join("root"), Path::new("/s"));
        let mut build = Report::default();
        build.state.services.insert("system".into(), vec!["NetworkManager".into()]);
        assert!(plan_services(&env, &build, &Record::default(), &HashSet::new(), &HashSet::new(), false).is_err());
        assert!(plan_services(&env, &build, &Record::default(), &HashSet::new(), &HashSet::new(), true).is_ok());
    }
    #[test]
    fn root_files_are_copied_once() {
        let fixture = fixture(&["greetd"]);
        assert_eq!(run(&fixture, false).steps, [Step::Copy { destination: greetd(&fixture), backup: false }]);
        assert_eq!(fs::read_to_string(greetd(&fixture)).unwrap(), "greetd v1\n");
        assert!(!fs::symlink_metadata(greetd(&fixture)).unwrap().is_symlink());
        assert!(run(&fixture, false).steps.is_empty());
    }

    #[test]
    fn a_different_root_file_is_backed_up_before_the_first_copy() {
        let fixture = fixture(&["greetd"]);
        write(&greetd(&fixture), "distro default\n");
        let activation = run(&fixture, false);

        assert_eq!(activation.steps, [Step::Copy { destination: greetd(&fixture), backup: true }]);
        assert_eq!(fs::read_to_string(&activation.backups[0].1).unwrap(), "distro default\n");
        assert!(activation.backups[0].1.starts_with(fixture.env.backup_dir().join("system")));
    }

    #[test]
    fn edited_root_files_are_drift_until_forced() {
        let fixture = fixture(&["greetd"]);
        run(&fixture, false);
        fs::write(greetd(&fixture), "hand edit\n").unwrap();

        assert_eq!(run(&fixture, false).steps, [Step::Edited { destination: greetd(&fixture) }]);
        assert_eq!(fs::read_to_string(greetd(&fixture)).unwrap(), "hand edit\n");
        assert_eq!(run(&fixture, true).backups.len(), 1);
        assert_eq!(fs::read_to_string(greetd(&fixture)).unwrap(), "greetd v1\n");
    }

    #[test]
    fn root_files_nothing_declares_are_deleted() {
        let fixture = fixture(&["greetd"]);
        run(&fixture, false);
        fs::remove_file(fixture.repo.module_file("greetd")).unwrap();
        assert_eq!(run(&fixture, false).steps, [Step::Delete { destination: greetd(&fixture) }]);
        assert!(!greetd(&fixture).exists());
    }

    #[test]
    fn no_root_leaves_root_steps_for_the_next_activation() {
        let fixture = fixture(&["greetd", "syssvc", "usersvc"]);
        let no_root = || activate(&fixture.env, &fixture.runner, &fixture.repo, &Nobody, Options { no_root: true, ..Options::default() }).unwrap();
        let enable = |scope, name: &str| Step::Enable { scope, name: name.into() };

        // the user's own service goes in; the root file and the system service wait, and keep waiting
        let first = no_root();
        assert!(first.steps.contains(&enable(Scope::User, "usersvc")));
        assert!(first.deferred.contains(&Step::Copy { destination: greetd(&fixture), backup: false }));
        assert!(first.deferred.contains(&enable(Scope::System, "syssvc")));
        assert!(!greetd(&fixture).exists());
        let second = no_root();
        assert!(second.steps.is_empty());
        assert_eq!(second.deferred, first.deferred);

        // a full activation does what waited, and nothing else
        assert_eq!(run(&fixture, false).steps, first.deferred);
        assert!(greetd(&fixture).exists());

        // a dropped root file and system service are still known to be maw's afterwards
        ["greetd", "syssvc"].iter().for_each(|name| fs::remove_file(fixture.repo.module_file(name)).unwrap());
        let dropped = no_root();
        assert!(dropped.steps.is_empty() && greetd(&fixture).exists());
        assert_eq!(run(&fixture, false).steps, dropped.deferred);
        assert!(!greetd(&fixture).exists());
    }

    #[test]
    fn no_root_installs_no_packages() {
        let fixture = fixture(&[]);
        fs::write(fixture.repo.maw_file(), "{\n  packages = {\n    xbps = [ \"foot\" ];\n  };\n  services = { };\n  paths = { };\n}\n").unwrap();
        let activation = activate(&fixture.env, &fixture.runner, &fixture.repo, &Nobody, Options { no_root: true, ..Options::default() }).unwrap();
        assert_eq!(activation.deferred, [Step::Install { backend: "xbps".into(), package: "foot".into() }]);
        assert!(!fixture.runner.calls.borrow().iter().any(|call| call.contains("xbps-install")));
    }

    #[test]
    fn user_services_are_linked_enabled_and_restarted_on_change() {
        let fixture = fixture(&["usersvc"]);
        let first = run(&fixture, false);
        assert!(first.steps.contains(&Step::Enable { scope: Scope::User, name: "usersvc".into() }));

        let definition = fixture.env.home.join(".config/sv/usersvc");
        assert!(fs::read_to_string(definition.join("run")).unwrap().contains("exec sleep 1000"));
        assert!(definition.join("log/run").is_file());
        assert_eq!(fs::read_link(fixture.env.home.join(".config/service/usersvc")).unwrap(), definition);
        assert!(run(&fixture, false).steps.is_empty());

        // an edited service is restarted, not re-enabled
        fs::write(fixture.repo.module_file("usersvc"), "v2").unwrap();
        let changed = run(&fixture, false);
        assert!(changed.steps.contains(&Step::Restart { scope: Scope::User, name: "usersvc".into() }));
        assert!(!changed.steps.iter().any(|step| matches!(step, Step::Enable { .. })));
        assert_eq!(sv_calls(&fixture), [format!("sv restart {}", fixture.env.home.join(".config/service/usersvc").display())]);
    }

    #[test]
    fn system_services_are_copied_and_linked_as_root() {
        let fixture = fixture(&["syssvc"]);
        run(&fixture, false);
        let definition = fixture.env.sysroot.join("etc/sv/syssvc");
        assert!(fs::metadata(definition.join("run")).unwrap().permissions().mode() & 0o111 != 0);
        assert_eq!(fs::read_link(fixture.env.sysroot.join("var/service/syssvc")).unwrap(), definition);
    }

    #[test]
    fn removed_services_are_stopped_and_unlinked() {
        let fixture = fixture(&["usersvc"]);
        run(&fixture, false);
        fs::remove_file(fixture.repo.module_file("usersvc")).unwrap();

        let activation = run(&fixture, false);
        assert!(activation.steps.contains(&Step::Disable { scope: Scope::User, name: "usersvc".into() }));
        assert!(activation.steps.contains(&Step::Purge { scope: Scope::User, name: "usersvc".into() }));
        assert!(sv_calls(&fixture)[0].starts_with("sv down"));
        assert!(fs::symlink_metadata(fixture.env.home.join(".config/service/usersvc")).is_err());
        assert!(!fixture.env.home.join(".config/sv/usersvc").exists());
    }

    #[test]
    fn declared_stock_services_need_a_definition() {
        let fixture = fixture(&[]);
        set_services(&fixture, r#""nope""#);
        let result = activate(&fixture.env, &fixture.runner, &fixture.repo, &Nobody, Options::default());
        assert!(matches!(result, Err(crate::activate::ActivateError::UnknownService { .. })));

        // a stock service whose definition exists is just linked
        fs::create_dir_all(fixture.env.sysroot.join("etc/sv/dbus")).unwrap();
        set_services(&fixture, r#""dbus""#);
        assert_eq!(run(&fixture, false).steps, [Step::Enable { scope: Scope::System, name: "dbus".into() }]);

        // dropping a stock service disables it but never deletes its definition
        set_services(&fixture, "");
        assert_eq!(run(&fixture, false).steps, [Step::Disable { scope: Scope::System, name: "dbus".into() }]);
        assert!(fixture.env.sysroot.join("etc/sv/dbus").exists());
    }

    use std::os::unix::fs::PermissionsExt;
}
