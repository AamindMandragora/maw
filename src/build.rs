use crate::backend::{flatpak, spec_base, srcpkgs};
use crate::backup;
use crate::env::Env;
use crate::eval::{self, EvalError, RenderedFile};
use crate::init::runit::Runit;
use crate::init::{InitBackend, Scope};
use crate::inputs::{Inputs, InputsError, combine, hash_bytes, load_json, save_json};
use crate::registry::{self, Registry, RegistryError};
use crate::repo::{Repo, RepoError};
use crate::runner::Runner;
use crate::state::{MawState, StateError};
use crate::theme::{self, ThemeError, ThemeSettings};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error(transparent)]
    Eval(#[from] EvalError),
    #[error(transparent)]
    Inputs(#[from] InputsError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Theme(#[from] ThemeError),
    #[error("{key} is set to both {first} and {second}; declare it in one module")]
    DconfConflict { key: String, first: String, second: String },
    #[error("{path}")]
    Io { path: PathBuf, source: std::io::Error },
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> BuildError + '_ {
    move |source| BuildError::Io { path: path.into(), source }
}

// one rendered file under out/ and where it will be placed
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Output {
    pub name: String,
    pub key: String,
    pub out: PathBuf,
    pub destination: PathBuf,
    pub root: bool,
    pub executable: bool,
    pub hash: String,
    pub content: String,
    pub service: Option<ServiceRef>,
    // run after the file changes, so the running program reads it
    pub reload: Option<String>,
    // a file that follows the wallpaper is placed from maw's state dir; out/ keeps it with placeholder colors
    // instead, as (out/ path, content), so git sees only real config changes
    pub tracked: Option<(PathBuf, String)>,
}

// the service a file belongs to, so activation can enable and restart it
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ServiceRef {
    pub name: String,
    pub scope: Scope,
    pub enable: bool,
}

// dry_run writes nothing to out/; force overwrites files edited in place; no_build (activation only) skips nix and uses out/.maw/index.json;
// no_root (activation only) leaves what could ask for a password to the next activation
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub dry_run: bool,
    pub force: bool,
    pub no_build: bool,
    pub no_root: bool,
}

#[derive(Debug, Default)]
pub struct Report {
    pub evaluated: Vec<String>,
    pub written: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub outputs: Vec<Output>,
    // out/ files edited in place, left alone
    pub drifted: Vec<Output>,
    // edited out/ files moved aside by --force: (file, backup)
    pub backups: Vec<(PathBuf, PathBuf)>,
    pub registry: Registry,
    // what this machine declares: maw.nix's shared lists plus its own
    pub state: MawState,
    // maw.nix as written, every machine's lists included, for writing back
    pub raw_state: MawState,
    pub settings: Settings,
    // declared dconf values, GVariant text by key path
    pub dconf: BTreeMap<String, String>,
}

fn yes() -> bool {
    true
}

// maw's settings, from `maw = { ... };` in config.nix
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    // commit the repo and record a generation after each activation that changes something
    #[serde(default = "yes")]
    pub auto_commit: bool,
    // push every commit maw makes to the repo's remote
    #[serde(default = "yes")]
    pub auto_push: bool,
    // where maw keeps its void-packages clone for building srcpkgs; ~/ is home
    pub void_packages: Option<String>,
    // where maw keeps its nixpkgs clone for `src new --from-nix`; ~/ is home
    pub nixpkgs: Option<String>,
    // wrapper names for flatpak apps, by app id, where the default (the id's last part) doesn't suit
    #[serde(default)]
    pub flatpak_names: BTreeMap<String, String>,
    // how wallpaper palettes are made; setting it turns theming on
    pub theme: Option<ThemeSettings>,
    // the ssh key that decrypts encrypted files, if not ~/.ssh/id_ed25519 or id_rsa
    pub secret_key: Option<String>,
    // how uv installs a tool, by its name
    #[serde(default)]
    pub uv: BTreeMap<String, crate::backend::uv::ToolOptions>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { auto_commit: true, auto_push: true, void_packages: None, nixpkgs: None, flatpak_names: BTreeMap::new(), theme: None, secret_key: None, uv: BTreeMap::new() }
    }
}

impl Settings {
    // the void-packages clone: the configured path (~/ is home, relative is under home), else maw's own under ~/.local/share
    pub fn void_packages(&self, env: &Env) -> PathBuf {
        match self.void_packages.as_deref() {
            Some(path) => env.home.join(path.strip_prefix("~/").unwrap_or(path)),
            None => env.home.join(".local/share/maw/void-packages"),
        }
    }

    // the nixpkgs clone, configured or maw's own
    pub fn nixpkgs(&self, env: &Env) -> PathBuf {
        match self.nixpkgs.as_deref() {
            Some(path) => env.home.join(path.strip_prefix("~/").unwrap_or(path)),
            None => env.home.join(".local/share/maw/nixpkgs"),
        }
    }
}

impl Report {
    pub fn is_empty(&self) -> bool {
        self.evaluated.is_empty() && self.written.is_empty() && self.removed.is_empty() && self.drifted.is_empty()
    }
}

// what happened to one out/ file
#[derive(Debug, PartialEq)]
enum Placement {
    Unchanged,
    Written,
    Drifted,
    Replaced(PathBuf),
}

// renders every module into out/, re-evaluating only modules whose inputs changed
pub fn build(env: &Env, runner: &dyn Runner, repo: &Repo, options: Options) -> Result<Report, BuildError> {
    let inputs_file = env.state_dir.join("inputs");
    let mut inputs = Inputs::load(&inputs_file)?;

    let shared_hash = shared_hash(env, repo, &mut inputs)?;
    let (registry, raw_state) = load_registry(env, runner, repo, &mut inputs)?;
    let state = raw_state.here(&env.host);
    let settings = eval_settings(env, runner, repo, &shared_hash)?;
    if !options.dry_run {
        save_uv_options(env, &settings)?;
    }

    // the wallpaper theme, brought up to date before any module reads it; a dry run renders with the theme as it is
    if !options.dry_run {
        theme::ensure(env, runner, repo, settings.theme.as_ref())?;
    }
    let theme_file = theme::file(env);
    let theme_hash = if theme_file.exists() { inputs.hash(&theme_file)? } else { String::new() };

    // evaluate the modules, each keyed by its own file plus the shared inputs and the theme
    let keyed = repo
        .module_names()?
        .into_iter()
        .map(|name| Ok((name.clone(), combine(&[&inputs.hash(&repo.module_file(&name))?, &shared_hash, &theme_hash]))))
        .collect::<Result<Vec<_>, BuildError>>()?;
    let modules = eval::eval_modules(runner, env, &repo.root, &keyed)?;

    let files: Vec<&RenderedFile> = modules.iter().flat_map(|(_, files, _)| files).collect();
    let dconf = dconf_settings(&files)?;
    let mut outputs: Vec<Output> = files.iter().filter(|file| file.dconf.is_none()).flat_map(|file| themed_outputs(env, repo, &registry, file)).collect();
    outputs.extend(local_repo(env, repo, &state, &settings));
    outputs.extend(flatpak_wrappers(env, repo, &state, &settings));
    outputs.extend(turnstile_ready(env, repo, &files));
    let placements = place_all(env, &outputs, options)?;
    let tracked = write_tracked(&outputs, options.dry_run)?;

    // sort each file into the report by what happened to it
    let placed = || outputs.iter().zip(&placements);
    // the activation index lives in out/ too, written by activate rather than build
    let tracked_files = outputs.iter().filter_map(|output| Some(output.tracked.as_ref()?.0.clone()));
    let keep: HashSet<PathBuf> = outputs.iter().map(|output| output.out.clone()).chain(tracked_files).chain([index_file(repo)]).collect();
    let removed = [prune(&repo.out_dir(), &keep, options.dry_run)?, prune(&themed_dir(env, repo), &keep, options.dry_run)?].concat();
    let report = Report {
        evaluated: modules.iter().filter(|(_, _, fresh)| *fresh).map(|(name, _, _)| name.clone()).collect(),
        written: placed().filter(|(_, placement)| !matches!(placement, Placement::Unchanged | Placement::Drifted)).map(|(output, _)| output.out.clone()).chain(tracked).collect(),
        removed,
        drifted: placed().filter(|(_, placement)| **placement == Placement::Drifted).map(|(output, _)| output.clone()).collect(),
        backups: placed()
            .filter_map(|(output, placement)| match placement {
                Placement::Replaced(backup) => Some((output.out.clone(), backup.clone())),
                _ => None,
            })
            .collect(),
        outputs,
        registry,
        state,
        raw_state,
        settings,
        dconf,
    };

    inputs.save(&inputs_file)?;
    Ok(report)
}

// places every file in out/, checked against the hash maw last wrote there, and records the new hashes
// out/ files edited by hand since maw wrote them (through their links, usually), copied to the backups dir; for before
// something replaces out/ wholesale, like a pull or a rollback. Returns (file, copy)
pub fn save_edited_out(env: &Env, repo: &Repo) -> Result<Vec<(PathBuf, PathBuf)>, BuildError> {
    let recorded: BTreeMap<PathBuf, String> = load_json(&env.state_dir.join("outputs"))?;
    let edited = recorded.into_iter().filter(|(file, written)| file.starts_with(repo.out_dir()) && fs::read(file).is_ok_and(|bytes| hash_bytes(&bytes) != *written));
    edited
        .map(|(file, _)| {
            let copy = crate::backup::next_target(env, &file);
            fs::create_dir_all(copy.parent().unwrap()).map_err(io(&copy))?;
            fs::copy(&file, &copy).map_err(io(&file))?;
            Ok((file, copy))
        })
        .collect()
}

fn place_all(env: &Env, outputs: &[Output], options: Options) -> Result<Vec<Placement>, BuildError> {
    let recorded_file = env.state_dir.join("outputs");
    let recorded: BTreeMap<PathBuf, String> = load_json(&recorded_file)?;
    let placements = outputs
        .iter()
        .map(|output| place(env, output, recorded.get(&output.out), options))
        .collect::<Result<Vec<_>, BuildError>>()?;

    // drifted files keep their old record so they stay drifted until forced
    let now_recorded: BTreeMap<PathBuf, String> = outputs
        .iter()
        .zip(&placements)
        .filter_map(|(output, placement)| match placement {
            Placement::Drifted => Some((output.out.clone(), recorded.get(&output.out)?.clone())),
            _ => Some((output.out.clone(), output.hash.clone())),
        })
        .collect();
    if now_recorded != recorded && !options.dry_run {
        save_json(&recorded_file, &now_recorded)?;
    }
    Ok(placements)
}

// where activate records every file's source and destination, for activating without nix
pub fn index_file(repo: &Repo) -> PathBuf {
    repo.out_dir().join(".maw/index.json")
}

// /etc/xbps.d/10-maw-local.conf, making the void-packages clone's builds a repo xbps always sees; only while a source package is declared
fn local_repo(env: &Env, repo: &Repo, state: &MawState, settings: &Settings) -> Option<Output> {
    let declared = state.packages.get("xbps")?;
    declared.iter().any(|name| srcpkgs::is_source(&repo.srcpkgs_dir(), name)).then(|| {
        let repos: String = srcpkgs::local_repos(&settings.void_packages(env)).iter().map(|repo| format!("repository={}\n", repo.display())).collect();
        let content = format!("# written by maw: packages built from srcpkgs/\n{repos}");
        Output {
            name: ".maw".into(),
            key: "10-maw-local.conf".into(),
            out: repo.out_dir().join(".maw/10-maw-local.conf"),
            destination: env.sysroot.join("etc/xbps.d/10-maw-local.conf"),
            root: true,
            executable: false,
            hash: hash_bytes(content.as_bytes()),
            content,
            service: None,
            reload: None,
            tracked: None,
        }
    })
}

// every module's dconf values merged; a key two modules set differently is an error
fn dconf_settings(files: &[&RenderedFile]) -> Result<BTreeMap<String, String>, BuildError> {
    let mut declared = files.iter().filter_map(|file| file.dconf.as_ref()).flatten();
    declared.try_fold(BTreeMap::new(), |mut settings, (key, value)| match settings.insert(key.clone(), value.clone()) {
        Some(first) if first != *value => Err(BuildError::DconfConflict { key: key.clone(), first, second: value.clone() }),
        _ => Ok(settings),
    })
}

// a script in ~/.local/bin per declared flatpak app, so configs can run it by a short name
fn flatpak_wrappers(env: &Env, repo: &Repo, state: &MawState, settings: &Settings) -> Vec<Output> {
    let declared = state.packages.get("flatpak").into_iter().flatten();
    declared
        .map(|spec| {
            let id = spec_base(spec);
            let name = settings.flatpak_names.get(id).cloned().unwrap_or_else(|| flatpak::short_name(id));
            let content = format!("#!/bin/sh\n# written by maw: runs the flatpak {id}\nexec flatpak run {id} \"$@\"\n");
            Output {
                name: ".maw".into(),
                key: format!("flatpak/{name}"),
                out: repo.out_dir().join(".maw/flatpak").join(&name),
                destination: env.home.join(".local/bin").join(&name),
                root: false,
                executable: true,
                hash: hash_bytes(content.as_bytes()),
                content,
                service: None,
                reload: None,
                tracked: None,
            }
        })
        .collect()
}

// turnstile-ready's conf, when an enabled user service is core
fn turnstile_ready(env: &Env, repo: &Repo, files: &[&RenderedFile]) -> Option<Output> {
    let core: Vec<&str> = files.iter().filter(|file| file.service.as_ref().is_some_and(|service| service.core && service.enable)).map(|file| file.name.as_str()).collect();
    if core.is_empty() {
        return None;
    }
    let (destination, content) = crate::init::runit::ready_conf(env, &core);
    Some(Output {
        name: ".maw".into(),
        key: "turnstile-ready/conf".into(),
        out: repo.out_dir().join(".maw/turnstile-ready.conf"),
        destination,
        root: false,
        executable: false,
        hash: hash_bytes(content.as_bytes()),
        content,
        service: None,
        reload: None,
        tracked: None,
    })
}

// this machine's name as a file nix reads, written from the hostname the first time
fn ensure_host_file(env: &Env) -> Result<PathBuf, BuildError> {
    let file = env.host_file();
    if !file.exists() {
        fs::create_dir_all(&env.config_dir).map_err(io(&env.config_dir))?;
        fs::write(&file, format!("{}\n", env.host)).map_err(io(&file))?;
    }
    Ok(file)
}

// what every module depends on: config.nix, maw.nix, the maw lib, and this machine's name and hosts file
fn shared_hash(env: &Env, repo: &Repo, inputs: &mut Inputs) -> Result<String, BuildError> {
    let lib_hash = combine(&[
        &inputs.hash(&env.nix_dir().join("lib.nix"))?,
        &inputs.hash(&env.nix_dir().join("default.nix"))?,
        env!("CARGO_PKG_VERSION"),
    ]);
    // this machine's name changes what config.nix means, and so does any nix file in the repo it or a module imports
    let host_hash = inputs.hash(&ensure_host_file(env)?)?;
    // modules themselves are keyed one by one; helpers beside them in subdirs count here
    let modules = repo.root.join("modules");
    let shared = repo_nix_files(&repo.root).into_iter().filter(|file| file.parent() != Some(modules.as_path()));
    let repo_hashes = shared.map(|file| inputs.hash(&file)).collect::<Result<Vec<_>, _>>()?;
    let repo_hash = combine(&repo_hashes.iter().map(String::as_str).collect::<Vec<_>>());
    Ok(combine(&[&inputs.hash(&repo.maw_file())?, &lib_hash, &host_hash, &repo_hash]))
}

// every .nix file in the repo but rendered output, static files, and git's, in a fixed order
fn repo_nix_files(dir: &Path) -> Vec<PathBuf> {
    let skipped = ["out", "static", ".git"];
    let entries = fs::read_dir(dir).into_iter().flatten().filter_map(|entry| entry.ok()).map(|entry| entry.path());
    let mut files: Vec<PathBuf> = entries
        .filter(|path| !(path.parent() == Some(dir) && path.file_name().is_some_and(|name| skipped.contains(&name.to_string_lossy().as_ref()))))
        .flat_map(|path| match path.is_dir() {
            true => repo_nix_files(&path),
            false => path.extension().is_some_and(|ext| ext == "nix").then_some(path).into_iter().collect(),
        })
        .collect();
    files.sort();
    files
}

// config.nix's maw attrset, evaluated and cached like a module
fn eval_settings(env: &Env, runner: &dyn Runner, repo: &Repo, key: &str) -> Result<Settings, BuildError> {
    let value = eval::eval_settings(runner, env, &repo.root, key)?;
    Ok(serde_json::from_value(value).map_err(|source| EvalError::Shape { what: "config.nix maw".into(), source })?)
}

// maw.uv where the uv backend reads it, written only when it changed
fn save_uv_options(env: &Env, settings: &Settings) -> Result<(), BuildError> {
    let file = crate::backend::uv::options_file(env);
    if load_json::<BTreeMap<String, crate::backend::uv::ToolOptions>>(&file).ok().as_ref() != Some(&settings.uv) {
        save_json(&file, &settings.uv)?;
    }
    Ok(())
}

// maw.uv brought up to date from config.nix, before uv installs anything
pub fn refresh_uv_options(env: &Env, runner: &dyn Runner, repo: &Repo) -> Result<(), BuildError> {
    save_uv_options(env, &settings(env, runner, repo)?)
}

// maw's settings alone, without building any module
pub fn settings(env: &Env, runner: &dyn Runner, repo: &Repo) -> Result<Settings, BuildError> {
    let inputs_file = env.state_dir.join("inputs");
    let mut inputs = Inputs::load(&inputs_file)?;
    let key = shared_hash(env, repo, &mut inputs)?;
    inputs.save(&inputs_file)?;
    eval_settings(env, runner, repo, &key)
}

// shipped registry plus maw.nix path answers, each evaluated only when its file changed
pub fn load_registry(env: &Env, runner: &dyn Runner, repo: &Repo, inputs: &mut Inputs) -> Result<(Registry, MawState), BuildError> {
    let shipped_hash = inputs.hash(&env.registry_file())?;
    let shipped = eval::eval_file(runner, env, &env.registry_file(), "registry", &shipped_hash)?;
    let maw_hash = inputs.hash(&repo.maw_file())?;
    let state = eval::eval_file(runner, env, &repo.maw_file(), "maw", &maw_hash)?;
    Ok((Registry::new(&shipped, &state["paths"])?, MawState::from_value(&state)?))
}

// the out/ files a rendered file becomes: itself, or a service's files from the init backend
fn to_outputs(env: &Env, repo: &Repo, registry: &Registry, file: &RenderedFile) -> Vec<Output> {
    match &file.service {
        Some(service) => service_outputs(env, repo, &file.name, Scope::parse(&file.scope), service),
        None => vec![to_output(env, repo, registry, file)],
    }
}

// a service's files under out/sv/<name>/, headed for its definition dir
fn service_outputs(env: &Env, repo: &Repo, name: &str, scope: Scope, service: &crate::init::ServiceDef) -> Vec<Output> {
    let service_ref = ServiceRef { name: name.into(), scope, enable: service.enable };
    Runit
        .render(name, scope, service)
        .into_iter()
        .map(|(path, content, executable)| Output {
            name: name.into(),
            key: path.clone(),
            out: repo.out_dir().join("sv").join(name).join(&path),
            destination: Runit.definition(env, scope, name).join(&path),
            root: scope == Scope::System,
            executable,
            hash: hash_bytes(content.as_bytes()),
            content,
            service: Some(service_ref.clone()),
            reload: None,
            tracked: None,
        })
        .collect()
}

// a file's outputs; one that differs from its placeholder rendering follows the wallpaper, so it's placed from the
// state dir while out/ keeps the placeholder
fn themed_outputs(env: &Env, repo: &Repo, registry: &Registry, file: &RenderedFile) -> Vec<Output> {
    let live = to_outputs(env, repo, registry, file);
    let Some(plain) = &file.plain else { return live };
    let plain = to_outputs(env, repo, registry, plain);
    let paired = live.into_iter().zip(plain);
    paired
        .map(|(output, plain)| match output.content == plain.content {
            true => output,
            false => Output { out: themed_dir(env, repo).join(plain.out.strip_prefix(repo.out_dir()).unwrap_or(&plain.out)), tracked: Some((plain.out, plain.content)), ..output },
        })
        .collect()
}

// where this machine's themed files are kept, mirroring out/<host>/
pub fn themed_dir(env: &Env, repo: &Repo) -> PathBuf {
    env.state_dir.join("themed").join(&repo.host)
}

// out/ copies of themed files, with placeholder colors; returns the ones written
fn write_tracked(outputs: &[Output], dry_run: bool) -> Result<Vec<PathBuf>, BuildError> {
    let tracked = outputs.iter().filter_map(|output| output.tracked.as_ref().map(|(path, content)| (path, content, output.executable)));
    let stale = tracked.filter(|(path, content, _)| fs::read(path).ok().as_deref() != Some(content.as_bytes()));
    stale.map(|(path, content, executable)| if dry_run { Ok(path.clone()) } else { write_if_changed(path, content, executable).map(|_| path.clone()) }).collect()
}

// where a rendered file lives in out/ and at its destination
fn to_output(env: &Env, repo: &Repo, registry: &Registry, file: &RenderedFile) -> Output {
    let entry = registry.entry(&file.name);
    Output {
        name: file.name.clone(),
        key: file.key.clone(),
        out: repo.out_dir().join(&file.name).join(registry.out_name(&file.name, &file.key)),
        destination: registry::resolve(env, &registry.spec(&file.name, &file.key)),
        root: entry.root || file.scope == "root",
        executable: entry.executable || file.executable,
        hash: hash_bytes(file.content.as_bytes()),
        content: file.content.clone(),
        service: None,
        reload: file.reload.clone().or_else(|| entry.reload.clone()),
        tracked: None,
    }
}

// writes one out/ file, unless it was edited since maw last wrote it; --force backs up the edit first
fn place(env: &Env, output: &Output, recorded: Option<&String>, options: Options) -> Result<Placement, BuildError> {
    let current = fs::read(&output.out).ok().map(|bytes| hash_bytes(&bytes));
    let edited = matches!((&current, recorded), (Some(current), Some(written)) if current != written && *current != output.hash);
    if edited && (!options.force || options.dry_run) {
        return Ok(Placement::Drifted);
    }
    if options.dry_run {
        let stale = current.as_ref() != Some(&output.hash) || is_executable(&output.out) != output.executable;
        return Ok(if stale { Placement::Written } else { Placement::Unchanged });
    }

    let backup = if edited { Some(backup::backup(env, &output.out).map_err(io(&output.out))?) } else { None };
    let written = write_if_changed(&output.out, &output.content, output.executable)?;
    Ok(match (backup, written) {
        (Some(backup), _) => Placement::Replaced(backup),
        (None, true) => Placement::Written,
        (None, false) => Placement::Unchanged,
    })
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

// writes content unless the file already holds it with the right mode; true if written
fn write_if_changed(path: &Path, content: &str, executable: bool) -> Result<bool, BuildError> {
    let same_content = fs::read(path).is_ok_and(|existing| existing == content.as_bytes());
    if same_content && is_executable(path) == executable {
        return Ok(false);
    }

    fs::create_dir_all(path.parent().unwrap()).map_err(io(path))?;
    fs::write(path, content).map_err(io(path))?;
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(io(path))?;
    Ok(true)
}

// deletes files under dir that aren't kept, then any dirs left empty; returns deleted files, or with dry_run the ones it would delete
fn prune(dir: &Path, keep: &HashSet<PathBuf>, dry_run: bool) -> Result<Vec<PathBuf>, BuildError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(BuildError::Io { path: dir.into(), source }),
    };

    // recurse into dirs, delete unkept files, and flatten what was deleted
    let removed = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .map(|path| {
            if path.is_dir() {
                let inner = prune(&path, keep, dry_run)?;
                if !dry_run && fs::read_dir(&path).map_err(io(&path))?.next().is_none() {
                    fs::remove_dir(&path).map_err(io(&path))?;
                }
                Ok(inner)
            } else if keep.contains(&path) {
                Ok(Vec::new())
            } else {
                if !dry_run {
                    fs::remove_file(&path).map_err(io(&path))?;
                }
                Ok(vec![path])
            }
        })
        .collect::<Result<Vec<Vec<PathBuf>>, BuildError>>()?;
    Ok(removed.concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::fake::FakeRunner;
    use crate::testing::{fixture, write};

    fn module_evals(runner: &FakeRunner) -> usize {
        runner.calls.borrow().iter().filter(|call| call.contains("-A modules.")).count()
    }

    #[test]
    fn flatpaks_get_short_name_wrappers() {
        let fixture = fixture(&[]);
        let mut state = MawState::default();
        state.packages.insert("flatpak".into(), vec!["com.tomjwatson.Emote@abc".into(), "us.zoom.Zoom".into()]);
        let settings = Settings { flatpak_names: BTreeMap::from([("us.zoom.Zoom".into(), "zoom-meet".into())]), ..Settings::default() };

        let wrappers = flatpak_wrappers(&fixture.env, &fixture.repo, &state, &settings);
        let bin = fixture.env.home.join(".local/bin");
        assert_eq!(wrappers.iter().map(|wrapper| wrapper.destination.clone()).collect::<Vec<_>>(), [bin.join("emote"), bin.join("zoom-meet")]);
        assert!(wrappers[0].executable && wrappers[0].content.ends_with("exec flatpak run com.tomjwatson.Emote \"$@\"\n"));
    }

    // a user service rendered by a module, core or not, enabled or not
    fn service_file(name: &str, core: bool, enable: bool) -> RenderedFile {
        let service = crate::init::ServiceDef { run: "exec x".into(), log: true, enable, env: BTreeMap::new(), core };
        RenderedFile { name: name.into(), key: "service".into(), content: String::new(), executable: false, scope: "user".into(), service: Some(service), reload: None, dconf: None, plain: None }
    }

    #[test]
    fn a_file_that_follows_the_theme_is_placed_from_the_state_dir() {
        let fixture = fixture(&[]);
        let file = |content: &str| RenderedFile { name: "foot".into(), key: "main".into(), content: content.into(), executable: false, scope: "user".into(), service: None, reload: None, dconf: None, plain: None };
        let themed = RenderedFile { plain: Some(Box::new(file("color=808080\n"))), ..file("color=a1b2c3\n") };
        let steady = RenderedFile { plain: Some(Box::new(file("size=12\n"))), ..file("size=12\n") };

        let output = &themed_outputs(&fixture.env, &fixture.repo, &Registry::default(), &themed)[0];
        assert_eq!(output.out, themed_dir(&fixture.env, &fixture.repo).join("foot/config"));
        assert_eq!(output.tracked, Some((fixture.repo.out_dir().join("foot/config"), "color=808080\n".into())));
        assert_eq!(output.content, "color=a1b2c3\n");
        let output = &themed_outputs(&fixture.env, &fixture.repo, &Registry::default(), &steady)[0];
        assert_eq!((output.out.clone(), output.tracked.clone()), (fixture.repo.out_dir().join("foot/config"), None));

        // out/ gets the placeholder, written once
        assert_eq!(write_tracked(&themed_outputs(&fixture.env, &fixture.repo, &Registry::default(), &themed), false).unwrap(), [fixture.repo.out_dir().join("foot/config")]);
        assert_eq!(fs::read_to_string(fixture.repo.out_dir().join("foot/config")).unwrap(), "color=808080\n");
        assert!(write_tracked(&themed_outputs(&fixture.env, &fixture.repo, &Registry::default(), &themed), false).unwrap().is_empty());
    }

    #[test]
    fn enabled_core_services_make_turnstile_wait() {
        let fixture = fixture(&[]);
        let (dbus, pipewire, off, swaybg) = (service_file("dbus", true, true), service_file("pipewire", true, true), service_file("off", true, false), service_file("swaybg", false, true));
        let conf = turnstile_ready(&fixture.env, &fixture.repo, &[&dbus, &pipewire, &off, &swaybg]).unwrap();
        assert_eq!(conf.destination, fixture.env.home.join(".config/service/turnstile-ready/conf"));
        assert!(conf.content.ends_with("core_services=\"dbus pipewire\"\n"));
        assert!(turnstile_ready(&fixture.env, &fixture.repo, &[&swaybg]).is_none());
    }

    #[test]
    fn first_build_writes_and_second_is_a_no_op() {
        let fixture = fixture(&["foot", "scripts"]);
        let first = build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        assert_eq!(first.evaluated, ["foot", "scripts"]);
        assert_eq!(fs::read_to_string(fixture.repo.out_dir().join("foot/foot.ini")).unwrap(), "foot v1\n");

        let calls_before = fixture.runner.calls.borrow().len();
        let second = build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        assert!(second.is_empty());
        assert_eq!(fixture.runner.calls.borrow().len(), calls_before);
    }

    #[test]
    fn config_change_reevaluates_every_module() {
        let fixture = fixture(&["foot", "scripts"]);
        build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();

        fs::write(fixture.repo.config_file(), "{ changed = true; }").unwrap();
        let report = build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        assert_eq!(report.evaluated.len(), 2);
        assert_eq!(module_evals(&fixture.runner), 4);
    }

    #[test]
    fn module_change_reevaluates_only_that_module() {
        let fixture = fixture(&["foot", "scripts"]);
        build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();

        fs::write(fixture.repo.module_file("foot"), "# edited").unwrap();
        assert_eq!(build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap().evaluated, ["foot"]);
    }

    #[test]
    fn deleted_module_is_pruned_from_out() {
        let fixture = fixture(&["foot", "scripts"]);
        build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();

        fs::remove_file(fixture.repo.module_file("foot")).unwrap();
        let report = build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        assert_eq!(report.removed, [fixture.repo.out_dir().join("foot/foot.ini")]);
        assert!(!fixture.repo.out_dir().join("foot").exists());
    }

    #[test]
    fn outputs_carry_destination_and_mode() {
        let fixture = fixture(&["foot", "scripts"]);
        let report = build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();

        let scripts = report.outputs.iter().find(|output| output.name == "scripts").unwrap();
        assert_eq!(scripts.destination, fixture.env.home.join(".local/bin/config"));
        assert!(scripts.executable && is_executable(&scripts.out));
        assert_eq!(report.outputs[0].destination, fixture.env.home.join(".config/foot/foot.ini"));
    }

    #[test]
    fn void_packages_defaults_to_maws_own_clone() {
        let env = Env::new(Path::new("/h"), Path::new("/"), Path::new("/s"));
        let settings = |path: Option<&str>| Settings { void_packages: path.map(String::from), ..Settings::default() };
        assert_eq!(settings(None).void_packages(&env), PathBuf::from("/h/.local/share/maw/void-packages"));
        assert_eq!(settings(Some("~/src/vp")).void_packages(&env), PathBuf::from("/h/src/vp"));
        assert_eq!(settings(Some("/opt/vp")).void_packages(&env), PathBuf::from("/opt/vp"));
    }

    #[test]
    fn dry_run_reports_without_writing() {
        let fixture = fixture(&["foot"]);
        let report = build(&fixture.env, &fixture.runner, &fixture.repo, Options { dry_run: true, ..Options::default() }).unwrap();
        assert_eq!(report.written, [fixture.repo.out_dir().join("foot/foot.ini")]);
        assert!(!fixture.repo.out_dir().join("foot").exists());
        assert!(!fixture.env.state_dir.join("outputs").exists());
    }

    #[test]
    fn an_imported_nix_file_changing_reevaluates_modules() {
        let fixture = fixture(&["foot"]);
        write(&fixture.repo.root.join("lib/colors.nix"), "{ }\n");
        build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        let before = module_evals(&fixture.runner);

        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(fixture.repo.root.join("lib/colors.nix"), "{ a = 1; }\n").unwrap();
        build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        assert_eq!(module_evals(&fixture.runner), before + 1);
    }

    #[test]
    fn hand_edits_in_out_are_saved_before_out_is_replaced() {
        let fixture = fixture(&["foot"]);
        build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        assert!(save_edited_out(&fixture.env, &fixture.repo).unwrap().is_empty());

        let out = fixture.repo.out_dir().join("foot/foot.ini");
        fs::write(&out, "my edit\n").unwrap();
        let saved = save_edited_out(&fixture.env, &fixture.repo).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(fs::read_to_string(&saved[0].1).unwrap(), "my edit\n");
    }

    #[test]
    fn edited_out_file_is_drift_until_forced() {
        let fixture = fixture(&["foot"]);
        build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        let out = fixture.repo.out_dir().join("foot/foot.ini");
        fs::write(&out, "edited through the link\n").unwrap();

        // a module change would normally rewrite out/, but the edit is kept
        fs::write(fixture.repo.config_file(), "{ changed = true; }").unwrap();
        let report = build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap();
        assert_eq!(report.drifted.len(), 1);
        assert_eq!(fs::read_to_string(&out).unwrap(), "edited through the link\n");
        assert_eq!(build(&fixture.env, &fixture.runner, &fixture.repo, Options::default()).unwrap().drifted.len(), 1);

        let forced = build(&fixture.env, &fixture.runner, &fixture.repo, Options { force: true, ..Options::default() }).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), "foot v1\n");
        assert_eq!(fs::read_to_string(&forced.backups[0].1).unwrap(), "edited through the link\n");
    }
}
