use std::{
    env,
    error::Error,
    io::{BufRead, BufReader, Write, stdout},
    num::NonZero,
    process::{Command, Stdio},
};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_metadata::{Artifact, Message, Metadata, Package};

use crate::metadata::BoardSpecificMetadata;

pub fn find_package<'a>(
    explicit_name: Option<&str>,
    cargo_meta: &'a Metadata,
) -> Result<&'a Package, Box<dyn Error>> {
    let workspace_packages = cargo_meta.workspace_packages();

    if let Some(name) = explicit_name {
        return workspace_packages
            .into_iter()
            .find(|package| package.name.as_str() == name)
            .ok_or_else(|| format!("No package named `{name}` in this workspace").into());
    }

    let nuttx_packages: Vec<_> = workspace_packages
        .into_iter()
        .filter(|package| package.metadata.get("nuttx").is_some())
        .collect();

    let working_directory = env::current_dir()?;
    if let Some(package) = nuttx_packages
        .iter()
        .filter(|package| {
            package
                .manifest_path
                .parent()
                .is_some_and(|manifest_directory| working_directory.starts_with(manifest_directory))
        })
        .max_by_key(|package| package.manifest_path.as_str().len())
    {
        return Ok(package);
    }

    match nuttx_packages.as_slice() {
        [package] => Ok(package),
        [] => Err("No package in this workspace has a [package.metadata.nuttx] table".into()),
        _ => Err("Several packages in this workspace have NuttX metadata; pick one with -p".into()),
    }
}

pub enum CrateSelection<'a> {
    WorkspacePackage(&'a Package),
    Manifest(&'a Utf8Path),
}

impl CrateSelection<'_> {
    fn add_args(&self, command: &mut Command) {
        match self {
            Self::WorkspacePackage(package) => command.args(["--package", &package.name]),
            Self::Manifest(directory) => command
                .arg("--manifest-path")
                .arg(directory.join("Cargo.toml")),
        };
    }

    fn matches(&self, artifact: &Artifact) -> bool {
        match self {
            Self::WorkspacePackage(package) => artifact.package_id == package.id,
            Self::Manifest(directory) => artifact.manifest_path == directory.join("Cargo.toml"),
        }
    }
}

pub struct CargoInvocation<'a> {
    pub subcommand: &'a str,
    pub selection: CrateSelection<'a>,
    pub build_std: &'a str,
    pub target: &'a str,
    pub release: bool,
    pub jobs: Option<NonZero<usize>>,
    pub board_metadata: &'a BoardSpecificMetadata,
    pub include_directories: &'a [Utf8PathBuf],
    pub extra_args: &'a [String],
}

pub fn run_cargo(invocation: &CargoInvocation) -> Result<Option<Utf8PathBuf>, Box<dyn Error>> {
    let include_env_var_value = invocation
        .include_directories
        .iter()
        .map(|path| path.as_str())
        .collect::<Vec<_>>()
        .join(":");

    let forward_messages = has_message_format(invocation.extra_args);

    let mut command = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.arg(invocation.subcommand);

    if !forward_messages {
        command.arg("--message-format=json-render-diagnostics");
    }

    command
        .args([
            "-Zunstable-options",
            &format!("-Zbuild-std={}", invocation.build_std),
            "-Zjson-target-spec",
            "--target",
            invocation.target,
        ])
        .env("NUTTX_INCLUDE_DIR", include_env_var_value)
        .stdout(Stdio::piped());

    invocation.selection.add_args(&mut command);

    if invocation.subcommand == "build" {
        command.arg("--lib");
    }

    if invocation.release {
        command.arg("--release");
    }

    if let Some(jobs) = invocation.jobs {
        command.arg(format!("--jobs={jobs}"));
    }

    add_opt_level(&mut command, invocation.board_metadata);
    add_rustflags(&mut command, invocation.board_metadata);
    command.args(invocation.extra_args);

    let mut child = command
        .spawn()
        .map_err(|error| format!("Could not run cargo: {error}"))?;

    let reader = BufReader::new(child.stdout.take().ok_or("No stdout")?);
    let mut staticlib_path = None;

    for line in reader.lines() {
        let line = line?;

        if forward_messages {
            writeln!(stdout(), "{line}")?;
        }

        if let Ok(Message::CompilerArtifact(artifact)) = serde_json::from_str(&line)
            && invocation.selection.matches(&artifact)
            && artifact.target.is_staticlib()
            && let Some(path) = artifact
                .filenames
                .into_iter()
                .find(|path| path.extension() == Some("a"))
        {
            staticlib_path = Some(path);
        }
    }

    let exit_status = child.wait()?;
    if !exit_status.success() {
        return Err(format!("cargo {} failed ({exit_status})", invocation.subcommand).into());
    }

    Ok(staticlib_path)
}

fn has_message_format(extra_args: &[String]) -> bool {
    extra_args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--message-format" || arg.starts_with("--message-format="))
}

/// A rustflag would override the opt levels of `[profile.<name>.package.<package>]`
fn add_opt_level(command: &mut Command, board_metadata: &BoardSpecificMetadata) {
    if let Some(opt_level) = &board_metadata.opt_level {
        command
            .env("CARGO_PROFILE_DEV_OPT_LEVEL", opt_level)
            .env("CARGO_PROFILE_RELEASE_OPT_LEVEL", opt_level);
    }
}

fn add_rustflags(command: &mut Command, board_metadata: &BoardSpecificMetadata) {
    let mut board_flags = Vec::new();

    if let Some(target_cpu) = &board_metadata.target_cpu {
        board_flags.push(format!("-Ctarget-cpu={target_cpu}"));
    }

    if board_flags.is_empty() {
        return;
    }

    if let Ok(encoded) = env::var("CARGO_ENCODED_RUSTFLAGS") {
        let mut flags: Vec<_> = encoded
            .split('\x1f')
            .filter(|flag| !flag.is_empty())
            .map(str::to_string)
            .collect();
        flags.extend(board_flags);
        command.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
    } else {
        let mut flags: Vec<_> = env::var("RUSTFLAGS")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        flags.extend(board_flags);
        command.env("RUSTFLAGS", flags.join(" "));
    }
}
