use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use nix::unistd::{chown, Gid, Group, Uid, User};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use traffic_masq_protocol::InterfaceRole;
use zeroize::Zeroize;

use crate::app::init::{self, InitPlan, InitSystem, NativeRunner, ServiceStore};
use crate::app::service::{self, ServiceStatus};
use crate::atomic_file;
use crate::auth::{AuthService, MINIMUM_PASSWORD_CHARACTERS};
use crate::config::{
    AppConfig, DhcpClientInterfaceConfig, InterfaceConfig, CONFIG_ENV, DEFAULT_CONFIG_PATH,
};
use crate::netlink::{NetworkProvider, RtnetlinkNetworkProvider};

use super::process::ProcessGuard;

const ACCESS_GROUP: &str = "traffic-masq";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum DependencyPreset {
    Router,
    WifiAp,
    WifiClient,
    Wireguard,
}

#[derive(Debug, Clone, Args)]
pub struct InstallArgs {
    /// Never prompt; all ambiguous choices must be supplied explicitly
    #[arg(long)]
    pub non_interactive: bool,
    /// Existing local user to add to the traffic-masq access group
    #[arg(long, conflicts_with = "skip_user_access")]
    pub user: Option<String>,
    /// Do not grant a local user access to the TUI
    #[arg(long)]
    pub skip_user_access: bool,
    /// Dependency checks to perform (does not activate network features)
    #[arg(long, value_delimiter = ',', default_value = "router")]
    pub dependency_presets: Vec<DependencyPreset>,
    /// Install missing dependencies selected by --dependency-presets
    #[arg(long)]
    pub install_deps: bool,
    /// Read the initial device password from this file
    #[arg(long, value_name = "PATH", conflicts_with = "defer_password")]
    pub password_file: Option<PathBuf>,
    /// Leave first-time device password setup for later
    #[arg(long)]
    pub defer_password: bool,
    /// Start the daemon after installation and wait until its API is ready
    #[arg(long)]
    pub start: bool,
    /// Configure a free Ethernet interface to obtain a management IPv4 address by DHCP
    #[arg(long, value_name = "IFACE")]
    pub dhcp_client: Option<String>,
    /// Boot service integration; auto detects the running init, none removes our registration
    #[arg(long, value_enum, default_value = "auto")]
    pub init_system: InitSystem,
    /// Existing runit scan directory, when its location cannot be detected
    #[arg(long, value_name = "PATH")]
    pub runit_service_dir: Option<PathBuf>,
    /// Binary installation prefix
    #[arg(long, default_value = "/usr/local")]
    pub prefix: PathBuf,
    /// Print the complete plan without changing the machine
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Args)]
pub struct UninstallArgs {
    /// Binary installation prefix used during install
    #[arg(long, default_value = "/usr/local")]
    pub prefix: PathBuf,
    /// Show what would be removed without stopping the daemon or changing files
    #[arg(long)]
    pub dry_run: bool,
    /// Apply the removal plan without an interactive prompt
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Maximum time to wait for graceful daemon shutdown
    #[arg(long, default_value_t = 30)]
    pub timeout_seconds: u64,
}

/// Resolve the owned installation and remove it according to the supplied uninstall options.
pub async fn uninstall(args: UninstallArgs, config_override: Option<PathBuf>) -> Result<()> {
    uninstall_with_store(args, config_override, ServiceStore::host()).await
}

pub(crate) async fn uninstall_with_store(
    args: UninstallArgs,
    config_override: Option<PathBuf>,
    store: ServiceStore,
) -> Result<()> {
    let files = uninstall_files(&args.prefix)?;
    let resolved = crate::config::ResolvedConfig::load(config_override)?;
    let registration = store.load()?;
    if let Some(registration) = &registration {
        if registration.daemon != init::absolute_path(&args.prefix.join("sbin/traffic-masqd"))?
            || Some(&registration.config)
                != resolved
                    .source
                    .path()
                    .map(init::absolute_path)
                    .transpose()?
                    .as_ref()
        {
            bail!("installed init service uses {} and {}; pass its --prefix and --config to uninstall", registration.daemon.display(), registration.config.display());
        }
        store.validate_owned(registration)?;
        println!(
            "Disable and remove recorded {} boot service before removing binaries",
            registration.backend
        );
        registration.print_removal();
    }
    println!(
        "Stop traffic-masqd using configuration: {}",
        resolved.source
    );
    for path in &files {
        println!("Remove if present: {}", path.display());
    }
    println!(
        "Preserve configuration, passwords, state, logs, access group and dependency packages."
    );
    if args.dry_run {
        println!("Dry run completed; no changes were made.");
        return Ok(());
    }
    if !Uid::effective().is_root() {
        bail!("traffic-masqd uninstall must be run as root");
    }
    if !args.yes {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            bail!("non-interactive removal requires --yes; use --dry-run to inspect the plan");
        }
        if !prompt_yes_no("Apply this removal plan?", false)? {
            println!("Uninstallation cancelled; no changes were made.");
            return Ok(());
        }
    }
    let _installation_lock = store.lock_mutation()?;
    store.ensure_unchanged(registration.as_ref())?;
    if let Some(registration) = &registration {
        store.disable(registration, &NativeRunner).await?;
        store
            .stop(
                registration,
                &NativeRunner,
                Duration::from_secs(args.timeout_seconds),
            )
            .await?;
    }
    service::stop(&resolved.config, Duration::from_secs(args.timeout_seconds))
        .await
        .context("daemon shutdown failed; installed files were not removed")?;
    let _guard = ProcessGuard::acquire(&resolved.config.runtime.pid_path)
        .context("daemon restarted during uninstallation; installed files were not removed")?;
    if let Some(registration) = &registration {
        store.remove(registration, &NativeRunner).await?;
    }
    remove_uninstall_files(&files)?;
    println!("traffic-masq uninstalled. Configuration, passwords, state and logs were preserved.");
    Ok(())
}

fn uninstall_files(prefix: &Path) -> Result<Vec<PathBuf>> {
    validate_prefix(prefix)?;
    let files: Vec<_> = [
        "bin/traffic-masq",
        "share/doc/traffic-masq/README.md",
        "share/doc/traffic-masq/config.example.toml",
        "sbin/traffic-masqd",
    ]
    .iter()
    .map(|name| prefix.join(name))
    .collect();
    for path in &files {
        validate_destination(path, "uninstall target")?;
    }
    Ok(files)
}

fn remove_uninstall_files(files: &[PathBuf]) -> Result<()> {
    // Recheck the complete plan before removing any file. Never recurse into directories.
    for path in files {
        validate_destination(path, "uninstall target")?;
    }
    for path in files {
        match fs::remove_file(path) {
            Ok(()) => println!("Removed {}", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(error).with_context(|| format!("failed to remove {}; earlier files may already have been removed; rerun uninstall to finish", path.display())),
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackageManager {
    Apt,
    Dnf,
    Pacman,
}

#[derive(Debug)]
struct DependencyPlan {
    missing: Vec<&'static str>,
    command: Option<Vec<OsString>>,
    automatic_safe: bool,
    diagnostics: Vec<String>,
}

struct InstallPlan {
    user: Option<String>,
    presets: BTreeSet<DependencyPreset>,
    install_deps: bool,
    password: Option<zeroize::Zeroizing<String>>,
    start: bool,
    config_path: PathBuf,
    daemon_source: PathBuf,
    tui_source: PathBuf,
    daemon_destination: PathBuf,
    tui_destination: PathBuf,
    config: AppConfig,
    config_exists: bool,
    dhcp_client: Option<String>,
    auth_initialized: bool,
    dependencies: DependencyPlan,
    init: InitPlan,
}

fn offer_quick_install(args: &InstallArgs, config: &Path) -> bool {
    !args.non_interactive
        && args.user.is_none()
        && !args.skip_user_access
        && args.dependency_presets == [DependencyPreset::Router]
        && args.password_file.is_none()
        && !args.defer_password
        && args.dhcp_client.is_none()
        && args.init_system == InitSystem::Auto
        && args.runit_service_dir.is_none()
        && args.prefix == Path::new("/usr/local")
        && config == Path::new(DEFAULT_CONFIG_PATH)
}

fn suggested_user() -> Option<String> {
    std::env::var("SUDO_USER").ok().filter(|name| {
        User::from_name(name)
            .ok()
            .flatten()
            .is_some_and(|user| !user.uid.is_root())
    })
}

enum InstallMode {
    Recommended,
    Custom,
    Cancel,
}

async fn choose_mode() -> Result<InstallMode> {
    println!("Welcome to traffic-masq\n");
    if let Ok(provider) = RtnetlinkNetworkProvider::connect() {
        if let Ok(links) = provider.list_interfaces().await {
            for link in links.iter().filter(|link| link.name != "lo") {
                let kind = if link.is_wireless { "Wi-Fi" } else { "Network" };
                let state = if link.is_up { "up" } else { "down" };
                println!("  {kind:8} {:16} {state}", link.name);
            }
        }
    }
    println!("\n1  Recommended installation");
    println!("   Check routing dependencies, start the daemon and open setup.");
    println!("   Enable startup on supported systems. Keep existing interface owners.");
    println!("2  Custom installation (access, packages, startup, paths and DHCP)");
    println!("3  Cancel");
    loop {
        match prompt("Choose [1]: ")?.as_str() {
            "" | "1" => return Ok(InstallMode::Recommended),
            "2" => return Ok(InstallMode::Custom),
            "3" => return Ok(InstallMode::Cancel),
            _ => println!("Enter 1, 2 or 3."),
        }
    }
}

/// Resolve installation choices, validate the installation plan, and apply it when requested.
pub async fn run(mut args: InstallArgs, config_override: Option<PathBuf>) -> Result<()> {
    if !Uid::effective().is_root() {
        bail!("traffic-masqd install must be run as root");
    }
    if !args.non_interactive && (!io::stdin().is_terminal() || !io::stdout().is_terminal()) {
        bail!("interactive installation requires a terminal; use --non-interactive and provide all required choices");
    }

    let mut config_path = config_override
        .or_else(|| std::env::var_os(CONFIG_ENV).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH));
    let mut quick = false;
    if offer_quick_install(&args, &config_path) && !config_path.try_exists()? {
        match choose_mode().await? {
            InstallMode::Recommended => quick = true,
            InstallMode::Custom => {}
            InstallMode::Cancel => {
                println!("Installation cancelled. No changes were made.");
                return Ok(());
            }
        }
    }
    if !quick {
        print_network_preflight(&[]).await;
    }
    loop {
        let password = if quick {
            args.user = suggested_user();
            args.install_deps = true;
            args.start = true;
            None
        } else if args.non_interactive {
            validate_unattended(&args)?;
            None
        } else {
            interactive_choices(&mut args, &mut config_path).await?
        };
        let mut plan = match build_plan(&args, config_path.clone(), password).await {
            Ok(plan) => plan,
            Err(error) if !args.non_interactive => {
                eprintln!("Preflight failed: {error:#}");
                if prompt_yes_no("Edit installation choices and retry?", false)? {
                    quick = false;
                    continue;
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if quick && plan.config_exists {
            bail!("Configuration appeared during setup. Rerun the installer to review it.");
        }
        let compact = quick && !args.dry_run && plan.init.previous.is_none();
        if compact {
            if !confirm_recommended(&plan).await? {
                println!("Installation cancelled. No changes were made.");
                return Ok(());
            }
        } else {
            if quick {
                print_network_preflight(&[]).await;
            }
            print_plan(&plan);
        }
        let managed = managed_interfaces(&plan.config);
        if !managed.is_empty() {
            println!("\nThe planned configuration assigns these interfaces to traffic-masq:");
            print_network_preflight(&managed).await;
        }
        if args.dry_run {
            plan.password.zeroize();
            println!("Dry run completed; no changes were made.");
            return Ok(());
        }
        if !args.non_interactive
            && !compact
            && !prompt_yes_no("Apply this installation plan?", true)?
        {
            plan.password.zeroize();
            if prompt_yes_no("Edit installation choices?", false)? {
                quick = false;
                continue;
            }
            println!("Installation cancelled; no changes were made.");
            return Ok(());
        }
        apply_plan(&mut plan).await?;
        if quick {
            let status = Command::new(&plan.tui_destination)
                .arg("--socket")
                .arg(&plan.config.runtime.socket_path)
                .status()
                .context("Installation completed. Could not launch the local TUI")?;
            if !status.success() {
                bail!(
                    "Installation completed. Reopen setup with sudo {} --socket {}",
                    shell_path(&plan.tui_destination),
                    shell_path(&plan.config.runtime.socket_path)
                );
            }
        }
        return Ok(());
    }
}

fn validate_unattended(args: &InstallArgs) -> Result<()> {
    if args.user.is_none() && !args.skip_user_access {
        bail!("non-interactive installation requires either --user USER or --skip-user-access");
    }
    if args.password_file.is_none() && !args.defer_password {
        bail!(
            "non-interactive installation requires either --password-file PATH or --defer-password"
        );
    }
    Ok(())
}

async fn interactive_choices(
    args: &mut InstallArgs,
    config_path: &mut PathBuf,
) -> Result<Option<zeroize::Zeroizing<String>>> {
    println!("traffic-masq installation\n");
    let suggested = args
        .user
        .clone()
        .or_else(suggested_user)
        .filter(|u| u != "root")
        .filter(|u| User::from_name(u).ok().flatten().is_some());
    if !args.skip_user_access {
        let label = match &suggested {
            Some(u) => format!("User allowed to access the TUI [{u}] (enter '-' to skip): "),
            None => "User allowed to access the TUI [- = root-only access]: ".into(),
        };
        loop {
            let answer = prompt(&label)?;
            if answer == "-" || (answer.is_empty() && suggested.is_none()) {
                args.user = None;
                break;
            }
            let candidate = if answer.is_empty() {
                suggested.clone()
            } else {
                Some(answer)
            };
            if let Some(name) = candidate {
                if User::from_name(&name)?.is_some_and(|u| !u.uid.is_root()) {
                    args.user = Some(name);
                    break;
                }
            }
            println!("Enter an existing non-root user, or '-' to explicitly skip access setup.");
        }
        args.skip_user_access = args.user.is_none();
    }

    println!("\nDependency presets select checks and packages only; they do not enable network features.");
    let defaults = preset_names(args.dependency_presets.iter().copied());
    println!("Available: router, wifi-ap, wifi-client, wireguard; enter 'none' for no dependency checks.");
    loop {
        let answer = prompt(&format!("Dependency presets [{defaults}]: "))?;
        if answer.trim().is_empty() {
            break;
        }
        match parse_dependency_presets(&answer) {
            Ok(presets) => {
                args.dependency_presets = presets;
                break;
            }
            Err(error) => println!("{error}"),
        }
    }
    args.install_deps = prompt_yes_no("Install missing dependencies?", true)?;
    args.start = prompt_yes_no("Start the daemon after installation?", true)?;
    if args.init_system != InitSystem::None
        && !prompt_yes_no(
            "Enable daemon autostart at boot (detect init system)?",
            true,
        )?
    {
        args.init_system = InitSystem::None;
    }
    if prompt_yes_no("Advanced settings?", false)? {
        let prefix = prompt(&format!("Binary prefix [{}]: ", args.prefix.display()))?;
        if !prefix.is_empty() {
            args.prefix = PathBuf::from(prefix);
        }
        let path = prompt(&format!("Configuration path [{}]: ", config_path.display()))?;
        if !path.is_empty() {
            *config_path = PathBuf::from(path);
        }
    }
    if !config_path.try_exists()? {
        println!("Use a free Ethernet port on a network with a DHCP server. Leave a port already providing management access under its current owner.");
        let default = args.dhcp_client.as_deref().unwrap_or("-");
        let answer = prompt(&format!(
            "Ethernet interface for DHCP [{default}] ('-' to skip): "
        ))?;
        match answer.as_str() {
            "" => {}
            "-" => args.dhcp_client = None,
            _ => args.dhcp_client = Some(answer),
        }
    } else if args.dhcp_client.is_some()
        && prompt_yes_no("Keep the existing configuration and skip DHCP setup?", true)?
    {
        args.dhcp_client = None;
    }
    let config = if config_path.exists() {
        AppConfig::load(config_path)?
    } else {
        AppConfig::default()
    };
    let dependencies =
        dependency_plan(&args.dependency_presets.iter().copied().collect(), &config)?;
    if args.install_deps
        && !dependencies.missing.is_empty()
        && (!dependencies.automatic_safe || dependencies.command.is_none())
    {
        println!("Automatic dependency installation is unavailable. Install {} manually; package hooks may start competing services.", dependencies.missing.join(", "));
        if !prompt_yes_no("Continue installation without installing packages?", false)? {
            bail!("Installation cancelled; no changes were made");
        }
        args.install_deps = false;
    }
    if read_auth_initialized(&config).await? {
        println!("Existing device password will be preserved.");
        return Ok(None);
    }
    if args.password_file.is_some() || args.defer_password {
        return Ok(None);
    }
    if !prompt_yes_no(
        "Set the device password now (otherwise initialize via sudo traffic-masq)?",
        false,
    )? {
        args.defer_password = true;
        return Ok(None);
    }
    let label =
        format!("New device password (at least {MINIMUM_PASSWORD_CHARACTERS} characters): ");
    loop {
        let first = zeroize::Zeroizing::new(rpassword::prompt_password(&label)?);
        if let Err(error) = validate_password(&first) {
            println!("{error}. Try again.");
            continue;
        }
        let second =
            zeroize::Zeroizing::new(rpassword::prompt_password("Repeat device password: ")?);
        if first != second {
            println!("Passwords do not match; try again.");
            continue;
        }
        return Ok(Some(first));
    }
}

async fn build_plan(
    args: &InstallArgs,
    config_path: PathBuf,
    interactive_password: Option<zeroize::Zeroizing<String>>,
) -> Result<InstallPlan> {
    validate_prefix(&args.prefix)?;
    let config_path = init::absolute_path(&config_path)?;
    let user = match &args.user {
        Some(name) => {
            let found =
                User::from_name(name).with_context(|| format!("failed to look up user {name}"))?;
            match found {
                Some(user) if !user.uid.is_root() => Some(name.clone()),
                Some(_) => {
                    bail!("root cannot be granted TUI access; use --skip-user-access to skip")
                }
                None => bail!("local user {name} does not exist"),
            }
        }
        None => None,
    };
    if Group::from_name(ACCESS_GROUP)?.is_none() && !command_exists("groupadd") {
        bail!("the access group does not exist and groupadd was not found in PATH");
    }
    if user.is_some() && !command_exists("usermod") {
        bail!("--user requires usermod, but it was not found in PATH");
    }
    let executable =
        std::env::current_exe().context("failed to resolve the installer executable")?;
    let (daemon_source, tui_source) = locate_binaries(&executable)?;
    validate_regular_executable(&daemon_source)?;
    validate_regular_executable(&tui_source)?;
    let daemon_destination = args.prefix.join("sbin/traffic-masqd");
    let tui_destination = args.prefix.join("bin/traffic-masq");
    validate_destination(&daemon_destination, "daemon destination")?;
    validate_destination(&tui_destination, "TUI destination")?;

    validate_destination(&config_path, "configuration destination")?;
    let config_exists = config_path.exists();
    let mut config = if config_exists {
        AppConfig::load(&config_path)?
    } else {
        AppConfig::default()
    };
    if let Some(interface) = &args.dhcp_client {
        require_new_dhcp_config(&config_path)?;
        configure_install_dhcp(&mut config, interface)?;
        check_install_dhcp_interface(interface).await?;
    }
    match config.runtime.socket_group.as_deref() {
        Some(ACCESS_GROUP) => {}
        Some(other) => bail!("{} already configures runtime.socket_group = {other:?}; refusing to overwrite it with {ACCESS_GROUP:?}", config_path.display()),
        None => config.runtime.socket_group = Some(ACCESS_GROUP.into()),
    }
    config.validate()?;
    super::runtime::validate_socket_directory(&config.runtime.socket_path)?;
    if service::status(&config).await? != ServiceStatus::Stopped {
        bail!("traffic-masqd is running or starting; stop it first with `traffic-masqd --config {} stop`", config_path.display());
    }

    let auth_initialized = read_auth_initialized(&config).await?;
    let presets = args.dependency_presets.iter().copied().collect();
    let dependencies = dependency_plan(&presets, &config)?;
    if args.install_deps && !dependencies.missing.is_empty() {
        if dependencies.command.is_none() {
            bail!("missing dependencies cannot be installed automatically: no supported package manager was found; install {} manually", dependencies.missing.join(", "));
        }
        if !dependencies.automatic_safe {
            bail!("automatic installation is unavailable for the selected Wi-Fi packages because package hooks may start competing services; install {} manually, then rerun without --install-deps", dependencies.missing.join(", "));
        }
    }
    let password = if auth_initialized {
        None
    } else if args.password_file.is_some() {
        read_password(args)?
    } else {
        interactive_password
    };
    if let Some(value) = &password {
        if let Err(error) = validate_password(value) {
            let mut password = password;
            password.zeroize();
            return Err(error);
        }
    }
    let init = InitPlan::build(
        &ServiceStore::host(),
        &init::HostFacts::discover(),
        args.init_system,
        &daemon_destination,
        &config_path,
        args.runit_service_dir.as_deref(),
        args.start,
    )?;
    Ok(InstallPlan {
        user,
        presets,
        install_deps: args.install_deps,
        password,
        start: args.start,
        config_path,
        daemon_source,
        tui_source,
        daemon_destination,
        tui_destination,
        config,
        config_exists,
        dhcp_client: args.dhcp_client.clone(),
        auth_initialized,
        dependencies,
        init,
    })
}

async fn read_auth_initialized(config: &AppConfig) -> Result<bool> {
    if !config.auth.database_path.exists() {
        return Ok(false);
    }
    let options = SqliteConnectOptions::new()
        .filename(&config.auth.database_path)
        .read_only(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| {
            format!(
                "failed to inspect existing authentication database {}",
                config.auth.database_path.display()
            )
        })?;
    let has_users: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'users')",
    )
    .fetch_one(&pool)
    .await?;
    if has_users == 0 {
        return Ok(false);
    }
    let initialized: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users WHERE username = 'device' AND enabled = 1)",
    )
    .fetch_one(&pool)
    .await?;
    Ok(initialized != 0)
}

fn read_password(args: &InstallArgs) -> Result<Option<zeroize::Zeroizing<String>>> {
    if let Some(path) = &args.password_file {
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("failed to inspect password file {}", path.display()))?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            bail!(
                "password file {} must be a regular, non-symlink file",
                path.display()
            );
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!(
                "password file {} must not be accessible by group or other users",
                path.display()
            );
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(path)?;
        let mut password = zeroize::Zeroizing::new(String::new());
        file.read_to_string(&mut password)?;
        while password.ends_with(['\n', '\r']) {
            password.pop();
        }
        return Ok(Some(password));
    }
    Ok(None)
}

fn validate_password(password: &str) -> Result<()> {
    if password.chars().count() < MINIMUM_PASSWORD_CHARACTERS {
        bail!("password must contain at least {MINIMUM_PASSWORD_CHARACTERS} characters");
    }
    Ok(())
}

fn locate_binaries(current: &Path) -> Result<(PathBuf, PathBuf)> {
    let parent = current
        .parent()
        .context("installer executable has no parent directory")?;
    let sibling = parent.join("traffic-masq");
    if sibling.is_file() {
        return Ok((current.to_path_buf(), sibling));
    }
    let adjacent_bin = parent.parent().map(|p| p.join("bin/traffic-masq"));
    if let Some(path) = adjacent_bin.filter(|p| p.is_file()) {
        return Ok((current.to_path_buf(), path));
    }
    bail!("could not find traffic-masq next to {} or in the adjacent bin directory; use a release archive containing both binaries", current.display())
}

fn validate_regular_executable(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("missing source binary {}", path.display()))?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.permissions().mode() & 0o111 == 0
    {
        bail!("{} is not a regular executable file", path.display());
    }
    Ok(())
}

fn validate_destination(path: &Path, label: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            bail!(
                "{label} {} must be a regular, non-symlink file when it exists",
                path.display()
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to inspect {label} {}", path.display()))
        }
    }
    let mut ancestor = path.parent();
    while let Some(candidate) = ancestor {
        match fs::symlink_metadata(candidate) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!("{label} has a symlinked parent: {}", candidate.display())
            }
            Ok(metadata) if !metadata.is_dir() => {
                bail!(
                    "{label} has a non-directory parent: {}",
                    candidate.display()
                )
            }
            Ok(_) => ancestor = candidate.parent(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => ancestor = candidate.parent(),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn validate_prefix(prefix: &Path) -> Result<()> {
    if !prefix.is_absolute() {
        bail!("--prefix must be an absolute path");
    }
    if prefix
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        bail!("--prefix must not contain '..' components");
    }
    Ok(())
}

fn dependency_plan(
    presets: &BTreeSet<DependencyPreset>,
    config: &AppConfig,
) -> Result<DependencyPlan> {
    let mut missing = Vec::new();
    let mut diagnostics = Vec::new();
    if presets.contains(&DependencyPreset::Router) {
        match Command::new("nft")
            .args(["--json", "list", "ruleset"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(_) => {
                diagnostics.push(
                    "nft was found, but the JSON ruleset check failed; JSON support or kernel nftables availability is inconclusive"
                        .into(),
                );
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => missing.push("nftables"),
            Err(e) => return Err(e.into()),
        }
        diagnostics.push(kernel_probe(
            "/proc/net/netfilter",
            "Kernel nftables support",
        ));
    }
    if presets.contains(&DependencyPreset::WifiAp) && !is_executable(&config.wifi.hostapd_binary) {
        missing.push("hostapd");
    }
    if presets.contains(&DependencyPreset::WifiClient)
        && !is_executable(&config.wifi_client.wpa_supplicant_binary)
    {
        missing.push("wpa_supplicant");
    }
    if presets.contains(&DependencyPreset::Wireguard) {
        diagnostics.push(kernel_probe(
            "/sys/module/wireguard",
            "Kernel WireGuard support",
        ));
    }
    missing.sort_unstable();
    missing.dedup();
    let manager = detect_package_manager();
    let command = manager.map(|m| package_command(m, &missing));
    let wifi_missing = missing
        .iter()
        .any(|p| *p == "hostapd" || *p == "wpa_supplicant");
    let automatic_safe = !(manager == Some(PackageManager::Apt) && wifi_missing);
    Ok(DependencyPlan {
        missing,
        command,
        automatic_safe,
        diagnostics,
    })
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}
fn kernel_probe(path: &str, label: &str) -> String {
    if Path::new(path).exists() {
        format!("{label}: detected")
    } else {
        format!("{label}: inconclusive (module may be loadable)")
    }
}
fn detect_package_manager() -> Option<PackageManager> {
    [
        ("apt-get", PackageManager::Apt),
        ("dnf", PackageManager::Dnf),
        ("pacman", PackageManager::Pacman),
    ]
    .into_iter()
    .find_map(|(b, m)| command_exists(b).then_some(m))
}
fn command_exists(binary: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|p| is_executable(&p.join(binary))))
        .unwrap_or(false)
}
fn package_command(manager: PackageManager, packages: &[&str]) -> Vec<OsString> {
    let mut out: Vec<OsString> = match manager {
        PackageManager::Apt => ["apt-get", "install", "--no-install-recommends", "-y"]
            .into_iter()
            .map(Into::into)
            .collect(),
        PackageManager::Dnf => ["dnf", "install", "-y"]
            .into_iter()
            .map(Into::into)
            .collect(),
        PackageManager::Pacman => ["pacman", "-S", "--needed", "--noconfirm"]
            .into_iter()
            .map(Into::into)
            .collect(),
    };
    out.extend(packages.iter().map(|package| {
        OsString::from(match (manager, *package) {
            (PackageManager::Apt, "wpa_supplicant") => "wpasupplicant",
            _ => package,
        })
    }));
    out
}

fn require_new_dhcp_config(path: &Path) -> Result<()> {
    if atomic_file::regular_file_exists(path)? {
        bail!(
            "--dhcp-client requires a new configuration; {} already exists. Omit --dhcp-client to use the saved configuration, or edit DHCP settings through the TUI.",
            path.display()
        );
    }
    Ok(())
}

fn configure_install_dhcp(config: &mut AppConfig, interface: &str) -> Result<()> {
    crate::config::validate_interface_name(interface)?;
    config.network.interfaces.insert(
        interface.to_owned(),
        InterfaceConfig {
            role: InterfaceRole::Input,
            managed: true,
            ipv4: None,
            dhcp_client: Some(DhcpClientInterfaceConfig {
                install_default_route: false,
                request_dns: false,
                ..DhcpClientInterfaceConfig::default()
            }),
            dhcp: None,
            wifi: None,
            wifi_client: None,
            wifi_concurrent: false,
            randomize_mac: false,
            mac_address: None,
        },
    );
    Ok(())
}

async fn check_install_dhcp_interface(name: &str) -> Result<()> {
    let network = RtnetlinkNetworkProvider::connect()?;
    let link = network
        .list_interfaces()
        .await?
        .into_iter()
        .find(|link| link.name == name)
        .with_context(|| format!("DHCP interface {name} is absent"))?;
    if name == "lo" || link.is_wireless || network.mac_address(name).await?.is_none() {
        bail!("DHCP interface {name} must be a wired Ethernet interface");
    }
    if !network.list_ipv4_addresses(name).await?.is_empty() {
        bail!("DHCP interface {name} already has an IPv4 address. Keep its current network configuration or select a free Ethernet interface.");
    }
    let report = traffic_masq_host_observation::scan_conflicts(&[name.to_owned()]).await;
    validate_install_dhcp_ownership(name, &report)
}

fn validate_install_dhcp_ownership(
    name: &str,
    report: &traffic_masq_host_observation::ConflictReport,
) -> Result<()> {
    if !report.incomplete.is_empty() {
        bail!("could not verify that DHCP interface {name} is free: network ownership observation is incomplete. Review --check-conflicts --interface {name} before retrying.");
    }
    let observed = report
        .interfaces
        .iter()
        .find(|interface| interface.name == name)
        .with_context(|| format!("could not verify network manager state for {name}"))?;
    for (manager, unmanaged) in [
        (
            "NetworkManager",
            observed.network_manager_managed == Some(false),
        ),
        (
            "systemd-networkd",
            observed.networkd_state.as_deref() == Some("unmanaged"),
        ),
    ] {
        if !unmanaged
            && report
                .processes
                .iter()
                .any(|process| process.name == manager)
        {
            bail!("could not confirm that {name} is unmanaged by {manager}. Select a free Ethernet interface or leave DHCP setup to the current network manager.");
        }
    }
    // These candidates have no per-interface unmanaged proof in the scanner.
    // Their presence is uncertainty, rather than proof they own this port.
    for process in &report.processes {
        if matches!(
            process.name.as_str(),
            "dhclient" | "dhcpcd" | "udhcpc" | "connman" | "wickedd" | "wickedd-nanny"
        ) {
            bail!("could not confirm that {name} is unmanaged while {} is running. The installer cannot determine which interfaces it controls; omit --dhcp-client and configure DHCP after verifying interface ownership.", process.name);
        }
    }
    Ok(())
}

async fn confirm_recommended(plan: &InstallPlan) -> Result<bool> {
    let report = traffic_masq_host_observation::scan_conflicts(&[]).await;
    println!("\nRecommended installation in /usr/local");
    println!("  Configuration: {}", plan.config_path.display());
    println!(
        "  Local access: {}",
        plan.user.as_deref().unwrap_or("root only")
    );
    println!(
        "  Startup: start now, boot service: {}",
        plan.init
            .desired
            .as_ref()
            .map_or_else(|| "none".into(), |reg| reg.backend.to_string())
    );
    println!("  Next: create a device password and choose a task.");
    if !plan.dependencies.missing.is_empty() {
        println!(
            "  Packages to install: {}",
            plan.dependencies.missing.join(", ")
        );
    }
    for message in &plan.dependencies.diagnostics {
        println!("  {message}");
    }
    if report.exit_code() != 0 {
        println!(
            "  Network check: {} services, {} resources, {} incomplete checks.",
            report.processes.len(),
            report.resources.len(),
            report.incomplete.len()
        );
        println!("  No interface takeover. Review conflicts before configuring ports.");
    }
    loop {
        match prompt("Install? [Y/n/d for details] ")?
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            "d" => {
                println!("{}", report.render());
                print_plan(plan);
            }
            _ => println!("Enter y to install, n to cancel or d for details."),
        }
    }
}

fn print_plan(plan: &InstallPlan) {
    println!("\nInstallation plan:");
    println!(
        "  Install missing packages: {}",
        if plan.install_deps {
            "yes"
        } else {
            "no (manual setup)"
        }
    );
    println!(
        "  Daemon: {} <- {}",
        plan.daemon_destination.display(),
        plan.daemon_source.display()
    );
    println!(
        "  TUI: {} <- {}",
        plan.tui_destination.display(),
        plan.tui_source.display()
    );
    println!(
        "  Config: {} ({})",
        plan.config_path.display(),
        if plan.config_exists {
            "preserve existing settings"
        } else if plan.dhcp_client.is_some() {
            "create new configuration with a DHCP client"
        } else {
            "create safe defaults with no managed interfaces"
        }
    );
    if let Some(name) = &plan.dhcp_client {
        println!("  DHCP client: {name}; request an IPv4 address, omit the default route and DNS");
    }
    println!(
        "  State: {} (preserved)",
        plan.config.runtime.state_dir.display()
    );
    println!(
        "  Runtime: {}",
        plan.config
            .runtime
            .socket_path
            .parent()
            .unwrap_or(Path::new("/run/traffic-masq"))
            .display()
    );
    println!("  Logs: {}", plan.config.runtime.log_dir.display());
    println!(
        "  TUI access: {}",
        plan.user
            .as_deref()
            .map(|u| format!("user {u}, group {ACCESS_GROUP}"))
            .unwrap_or_else(|| "no user selected".into())
    );
    println!(
        "  Dependency presets: {}",
        preset_names(plan.presets.iter().copied())
    );
    println!(
        "  Missing dependencies: {}",
        if plan.dependencies.missing.is_empty() {
            "none".into()
        } else {
            plan.dependencies.missing.join(", ")
        }
    );
    if let Some(command) = &plan.dependencies.command {
        if !plan.dependencies.missing.is_empty() {
            println!(
                "  Package command: {}",
                command
                    .iter()
                    .map(|v| v.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
    }
    for diagnostic in &plan.dependencies.diagnostics {
        println!("  {diagnostic}");
    }
    println!(
        "  Password: {}",
        if plan.auth_initialized {
            "preserve existing credential"
        } else if plan.password.is_some() {
            "initialize (value hidden)"
        } else {
            "defer setup"
        }
    );
    println!(
        "  Start now: {}",
        if plan.start {
            "yes; an existing desired configuration may resume convergence"
        } else {
            "no"
        }
    );
    plan.init.print();
}

async fn apply_plan(plan: &mut InstallPlan) -> Result<()> {
    let mut completed = Vec::new();
    let result = apply_plan_inner(plan, &mut completed).await;
    plan.password.zeroize();
    result.with_context(|| format!("Completed steps: {}. The failed step may have partially changed the system. Persistent state and packages were not removed. Correct the reported error and rerun the installer with the same configuration {} (stop the daemon first if running).", if completed.is_empty() { "none".into() } else { completed.join(", ") }, shell_path(&plan.config_path)))
}

async fn apply_plan_inner(plan: &mut InstallPlan, completed: &mut Vec<&'static str>) -> Result<()> {
    let store = ServiceStore::host();
    let _installation_lock = store.lock_mutation()?;
    store.ensure_unchanged(plan.init.previous.as_ref())?;
    if plan.dhcp_client.is_some() {
        require_new_dhcp_config(&plan.config_path)?;
    }
    if let Some(previous) = &plan.init.previous {
        store
            .stop(previous, &NativeRunner, Duration::from_secs(60))
            .await?;
        completed.push("previous init service quiesced");
    }
    let install_guard = ProcessGuard::acquire(&plan.config.runtime.pid_path)
        .context("traffic-masqd started after installation preflight; stop it and retry")?;
    if plan.install_deps && !plan.dependencies.missing.is_empty() {
        let command = plan
            .dependencies
            .command
            .as_ref()
            .expect("preflight command");
        let status = Command::new(&command[0])
            .args(&command[1..])
            .status()
            .context("failed to start package manager")?;
        if !status.success() {
            bail!("package installation failed with status {status}; completed package actions were not rolled back. Fix the package-manager error and rerun the installer");
        }
        completed.push("package manager completed");
        println!("\nRechecking networking after package installation (package hooks may start services):");
        print_network_preflight(&managed_interfaces(&plan.config)).await;
        let remaining = dependency_plan(&plan.presets, &plan.config)?;
        if !remaining.missing.is_empty() {
            bail!("package manager completed, but these dependencies are still unavailable: {}. Package changes were not rolled back; fix the dependency paths or packages and rerun", remaining.missing.join(", "));
        }
    }
    if let Some(name) = &plan.dhcp_client {
        check_install_dhcp_interface(name).await?;
    }
    let access_gid = ensure_group()?;
    completed.push("access group ready");
    install_binary(&plan.daemon_source, &plan.daemon_destination)?;
    completed.push("daemon binary installed");
    install_binary(&plan.tui_source, &plan.tui_destination)?;
    completed.push("TUI binary installed");
    write_config(plan)?;
    completed.push("configuration prepared");
    prepare_directories(&plan.config, access_gid)?;
    completed.push("directories prepared");
    if let Some(user) = &plan.user {
        add_user_to_group(user)?;
        completed.push("user access granted");
    }
    if !plan.auth_initialized {
        if let Some(password) = &plan.password {
            let auth = AuthService::open(&plan.config.auth).await?;
            auth.initialize_device_password(password).await?;
            completed.push("device password initialized");
        }
    }
    plan.init.apply(&store, &NativeRunner).await?;
    completed.push("boot service registration prepared");
    drop(install_guard);
    plan.init.activate_runit(&store)?;
    println!("Installation completed.");
    if let Some(user) = &plan.user {
        println!("{user} was added to {ACCESS_GROUP}. Sign out and back in before using the TUI without sudo.");
    }
    let needs_password = !plan.auth_initialized && plan.password.is_none();
    if plan.start {
        let _startup_attempt = service::acquire_startup_attempt(&plan.config)?;
        let report_preparation_error = service::clear_startup_recovery_report(&plan.config)
            .err()
            .map(|error| format!("{error:#}"));
        let started = if let Some(registration) = &plan.init.desired {
            init::start(registration, &plan.config, Duration::from_secs(10)).await
        } else {
            service::start_executable(
                &plan.daemon_destination,
                &plan.config,
                Some(&plan.config_path),
                Duration::from_secs(10),
            )
            .await
        };
        match started {
            Ok(_) => println!("Daemon started and ready."),
            Err(error) => {
                let error = service::augment_start_error(
                    &plan.config,
                    error,
                    report_preparation_error.as_deref(),
                );
                bail!("installation completed, but daemon startup failed: {error:#}. Inspect diagnostics with: sudo {} --config {} logs", shell_path(&plan.daemon_destination), shell_path(&plan.config_path));
            }
        }
    }
    if let Some(registration) = &plan.init.desired {
        println!("Boot autostart enabled via {}.", registration.backend);
    } else {
        println!("No boot service is registered.");
    }
    if !plan.start {
        println!(
            "Start when ready: sudo {} --config {} start",
            shell_path(&plan.daemon_destination),
            shell_path(&plan.config_path)
        );
    }
    let next_step = if needs_password {
        "Set the device password in the local TUI"
    } else {
        "Open the TUI"
    };
    println!(
        "{next_step}: {}{} --socket {}",
        if needs_password || plan.user.is_none() {
            "sudo "
        } else {
            ""
        },
        shell_path(&plan.tui_destination),
        shell_path(&plan.config.runtime.socket_path)
    );
    if let Some(name) = &plan.dhcp_client {
        println!("DHCP on {name} needs a reachable DHCP server. Check the lease with `ip -4 addr show dev {name}` or on the DHCP server.");
    }
    println!("To configure additional interfaces, release them from their current owner and select them in Interfaces.");
    println!(
        "Recheck a selected interface: {} --check-conflicts --interface NAME",
        shell_path(&plan.tui_destination)
    );
    Ok(())
}

fn managed_interfaces(config: &AppConfig) -> Vec<String> {
    config
        .network
        .interfaces
        .iter()
        .filter(|(_, settings)| settings.managed)
        .map(|(name, _)| name.clone())
        .collect()
}

async fn print_network_preflight(interfaces: &[String]) {
    let report = traffic_masq_host_observation::scan_conflicts(interfaces).await;
    println!("\n{}", report.render());
    println!("Installation can proceed; these findings require review before network configuration. The installer does not release interfaces or stop foreign services.\n");
}

fn preset_names(presets: impl Iterator<Item = DependencyPreset>) -> String {
    let names = presets
        .map(|p| {
            p.to_possible_value()
                .expect("dependency preset")
                .get_name()
                .to_owned()
        })
        .collect::<Vec<_>>();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

fn parse_dependency_presets(input: &str) -> Result<Vec<DependencyPreset>> {
    if input.trim() == "none" {
        return Ok(Vec::new());
    }
    let mut presets = BTreeSet::new();
    for name in input.split(',').map(str::trim) {
        let preset = DependencyPreset::from_str(name, false).map_err(|_| {
            anyhow::anyhow!(
                "Unknown preset {name:?}; choose router,wifi-ap,wifi-client,wireguard or none."
            )
        })?;
        presets.insert(preset);
    }
    Ok(presets.into_iter().collect())
}

fn shell_path(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn ensure_group() -> Result<Gid> {
    if let Some(group) = Group::from_name(ACCESS_GROUP)? {
        return Ok(group.gid);
    }
    let status = Command::new("groupadd")
        .args(["--system", ACCESS_GROUP])
        .status()
        .context("failed to run groupadd")?;
    if !status.success() {
        bail!("groupadd failed with status {status}");
    }
    Group::from_name(ACCESS_GROUP)?
        .map(|g| g.gid)
        .context("access group was not visible after groupadd")
}

fn install_binary(source: &Path, destination: &Path) -> Result<()> {
    if source == destination {
        return Ok(());
    }
    let parent = destination
        .parent()
        .context("binary destination has no parent")?;
    fs::create_dir_all(parent)?;
    let bytes = fs::read(source).with_context(|| format!("failed to read {}", source.display()))?;
    atomic_file::replace(destination, &bytes, 0o755)
        .with_context(|| format!("failed to install {}", destination.display()))?;
    if Uid::effective().is_root() {
        chown(destination, Some(Uid::from_raw(0)), Some(Gid::from_raw(0)))?;
    }
    Ok(())
}

fn write_config(plan: &InstallPlan) -> Result<()> {
    let parent = plan
        .config_path
        .parent()
        .context("config path has no parent")?;
    let serialized = toml::to_string_pretty(&plan.config)?;
    if !plan.config_exists || plan.dhcp_client.is_some() {
        atomic_file::create_dir_all_durable(parent)?;
        atomic_file::create_new(&plan.config_path, serialized.as_bytes(), 0o640)
            .with_context(|| format!("failed to create {}", plan.config_path.display()))?;
    } else {
        fs::create_dir_all(parent)?;
        if AppConfig::load(&plan.config_path)?
            .runtime
            .socket_group
            .is_none()
        {
            atomic_file::replace(&plan.config_path, serialized.as_bytes(), 0o640)?;
        } else {
            fs::set_permissions(&plan.config_path, fs::Permissions::from_mode(0o640))?;
        }
    }
    chown(
        &plan.config_path,
        Some(Uid::from_raw(0)),
        Some(Gid::from_raw(0)),
    )?;
    Ok(())
}

fn prepare_directories(config: &AppConfig, access_gid: Gid) -> Result<()> {
    atomic_file::ensure_private_dir(&config.runtime.state_dir, 0o700)
        .map_err(anyhow::Error::new)?;
    fs::create_dir_all(&config.runtime.log_dir)?;
    fs::set_permissions(&config.runtime.log_dir, fs::Permissions::from_mode(0o750))?;
    chown(
        &config.runtime.log_dir,
        Some(Uid::from_raw(0)),
        Some(Gid::from_raw(0)),
    )?;
    super::runtime::prepare_socket_directory(&config.runtime.socket_path, Some(access_gid))?;
    Ok(())
}

fn add_user_to_group(user: &str) -> Result<()> {
    let status = Command::new("usermod")
        .args(["-aG", ACCESS_GROUP, user])
        .status()
        .context("failed to run usermod")?;
    if !status.success() {
        bail!("usermod failed with status {status}");
    }
    Ok(())
}

fn prompt(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    read_input(&mut io::stdin().lock())
}

fn read_input(reader: &mut impl io::BufRead) -> Result<String> {
    let mut value = String::new();
    if reader.read_line(&mut value)? == 0 {
        bail!("Input closed; installation cancelled without accepting a default");
    }
    Ok(value.trim().to_owned())
}
fn prompt_yes_no(label: &str, default: bool) -> Result<bool> {
    let suffix = if default { " [Y/n] " } else { " [y/N] " };
    loop {
        match prompt(&format!("{label}{suffix}"))?
            .to_ascii_lowercase()
            .as_str()
        {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("Please answer yes or no."),
        }
    }
}

#[cfg(test)]
mod tests;
