// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Publishing — struct.build/PB1-PB7, PB9, SG1-SG2.
//!
//! `rask publish` validates metadata, builds a reproducible tarball,
//! signs it with Ed25519 (SG1), and uploads it to the registry.
//! Publishing without a key requires `--unsigned` (SG2).

use colored::Colorize;
use std::path::{Path, PathBuf};
use std::process;

use crate::output;

/// Publish a package to the registry.
pub fn cmd_publish(path: &str, dry_run: bool, unsigned: bool, verbose: bool) {
    let root = Path::new(path).canonicalize().unwrap_or_else(|_| PathBuf::from(path));

    if !root.is_dir() {
        eprintln!("{}: not a directory: {}", output::error_label(), output::file_path(path));
        process::exit(1);
    }

    if !root.join(rask_resolve::package::MANIFEST_FILE).exists() {
        eprintln!("{}: no rask.toml found — cannot publish without a package manifest", output::error_label());
        process::exit(1);
    }

    // Discover package
    let mut registry = rask_resolve::PackageRegistry::new();
    let root_id = match registry.discover(&root) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("{}: {}", output::error_label(), e);
            process::exit(1);
        }
    };

    let manifest = match registry.get(root_id).and_then(|p| p.manifest.clone()) {
        Some(m) => m,
        None => {
            eprintln!("{}: rask.toml didn't load", output::error_label());
            process::exit(1);
        }
    };

    let mut errors = 0;

    // PB2: Required metadata — description and license
    if manifest.meta("description").is_none() {
        eprintln!("{}: missing `description` under [package] in rask.toml (PB2)", output::error_label());
        errors += 1;
    }
    if manifest.meta("license").is_none() {
        eprintln!("{}: missing `license` under [package] in rask.toml (PB2)", output::error_label());
        errors += 1;
    }

    // PB5: No path dependencies
    for dep in &manifest.deps {
        if dep.path.is_some() {
            eprintln!("{}: dep \"{}\" uses a path — packages with path deps cannot be published (PB5)",
                output::error_label(), dep.name);
            errors += 1;
        }
    }

    // AF6: the public API is kept, and current.
    errors += super::api_file::require_current(&root);

    if errors > 0 {
        eprintln!("\n{}", output::banner_fail("Publish", errors));
        process::exit(1);
    }

    // SG1/SG2: Load signing key (unless --unsigned)
    let signing_key = if unsigned {
        if verbose {
            println!("  {} publishing without signature (--unsigned)", "Warning:".yellow());
        }
        None
    } else {
        match rask_resolve::signing::load_signing_key() {
            Ok(kp) => {
                if verbose {
                    println!("  {} {}", "Signing key:".dimmed(), kp.fingerprint());
                }
                Some(kp)
            }
            Err(e) => {
                eprintln!("{}: {}", output::error_label(), e);
                eprintln!();
                eprintln!("  To publish unsigned: rask publish --unsigned");
                eprintln!("  To generate a key:   rask keys generate");
                process::exit(1);
            }
        }
    };

    // PB1: Pre-checks — run build (type-check + validation)
    if verbose {
        println!("  {} pre-checks...", "Running".dimmed());
    }
    let rask_exe = std::env::current_exe().unwrap_or_else(|_| "rask".into());
    let check_status = std::process::Command::new(&rask_exe)
        .args(["build", &root.to_string_lossy()])
        .status();

    match check_status {
        Ok(s) if s.success() => {
            if verbose {
                println!("  {} pre-checks passed", "OK".green());
            }
        }
        Ok(s) => {
            eprintln!("{}: pre-checks failed (exit {})", output::error_label(),
                s.code().unwrap_or(-1));
            process::exit(1);
        }
        Err(e) => {
            eprintln!("{}: failed to run pre-checks: {}", output::error_label(), e);
            process::exit(1);
        }
    }

    // PB9: a reminder that sketches shipped, never a gate.
    report_inferred_signatures(&root);

    // PB6: Build reproducible tarball
    // A file of this process's own, so two publishes or dry runs at once
    // don't build into the same tarball.
    let tarball_path = match super::own_temp_file(&format!("{}-{}", manifest.name, manifest.version), "tar.gz") {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}: no temporary file to build the tarball in: {}", output::error_label(), e);
            process::exit(1);
        }
    };

    let tarball_info = match rask_resolve::tarball::create_reproducible_tarball(&root, &tarball_path) {
        Ok(info) => info,
        Err(e) => {
            let _ = std::fs::remove_file(&tarball_path);
            eprintln!("{}: failed to create tarball: {}", output::error_label(), e);
            process::exit(1);
        }
    };

    // PB7: Size limit (10 MB)
    if tarball_info.size > rask_resolve::tarball::MAX_PUBLISH_SIZE {
        eprintln!("{}: package too large: {} bytes (max {} bytes)",
            output::error_label(),
            tarball_info.size,
            rask_resolve::tarball::MAX_PUBLISH_SIZE);
        eprintln!();
        eprintln!("File breakdown:");
        for (file_path, size) in &tarball_info.files {
            eprintln!("  {:>8} bytes  {}", size, file_path);
        }
        let _ = std::fs::remove_file(&tarball_path);
        process::exit(1);
    }

    // SG1: Sign the tarball
    let signature_info = signing_key.as_ref().map(|kp| {
        let tarball_bytes = std::fs::read(&tarball_path).unwrap_or_else(|e| {
            let _ = std::fs::remove_file(&tarball_path);
            eprintln!("{}: failed to read tarball for signing: {}", output::error_label(), e);
            process::exit(1);
        });
        let sig = kp.sign(&tarball_bytes);
        let pubkey = rask_resolve::signing::hex_encode(kp.verifying_key().as_bytes());
        (sig, pubkey, kp.fingerprint())
    });

    // PB3: Dry run — print summary and exit
    if dry_run {
        println!("  {} (dry run)", "Publish".yellow().bold());
        println!("  Package:  {} {}", manifest.name, manifest.version);
        println!("  Files:    {}", tarball_info.file_count);
        println!("  Size:     {} bytes", tarball_info.size);
        println!("  Checksum: {}", tarball_info.checksum);
        if let Some((_, _, ref fp)) = signature_info {
            println!("  Signed:   {}", fp);
        } else {
            println!("  Signed:   no (unsigned)");
        }
        if verbose {
            println!();
            for (file_path, size) in &tarball_info.files {
                println!("  {:>8} bytes  {}", size, file_path);
            }
        }
        let _ = std::fs::remove_file(&tarball_path);
        return;
    }

    // PB4: Authentication
    let token = match load_auth_token() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{}: {}", output::error_label(), e);
            let _ = std::fs::remove_file(&tarball_path);
            process::exit(1);
        }
    };

    // Upload to registry
    let reg_config = rask_resolve::registry::RegistryConfig::from_env();
    if verbose {
        println!("  {} to {}...", "Publishing".cyan(), reg_config.url);
    }

    let result = if let Some((ref sig, ref pubkey, _)) = signature_info {
        reg_config.publish_signed(
            &manifest.name, &manifest.version, &tarball_path, &token,
            sig, pubkey,
        )
    } else {
        reg_config.publish(&manifest.name, &manifest.version, &tarball_path, &token)
    };

    match result {
        Ok(()) => {
            println!("  {} {} {}",
                "Published".green().bold(), manifest.name, manifest.version);
            if let Some((_, _, ref fp)) = signature_info {
                println!("  Signed with {}", fp);
            }
        }
        Err(e) => {
            eprintln!("{}: upload failed: {}", output::error_label(), e);
            let _ = std::fs::remove_file(&tarball_path);
            process::exit(1);
        }
    }

    let _ = std::fs::remove_file(&tarball_path);
}

/// Load auth token from RASK_REGISTRY_TOKEN env or ~/.rask/credentials (PB4).
fn load_auth_token() -> Result<String, String> {
    if let Ok(token) = std::env::var("RASK_REGISTRY_TOKEN") {
        if !token.is_empty() {
            return Ok(token);
        }
    }

    let credentials_path = home_dir()
        .ok_or_else(|| "cannot determine home directory".to_string())?
        .join(".rask")
        .join("credentials");

    let content = std::fs::read_to_string(&credentials_path)
        .map_err(|_| format!(
            "no auth token: set RASK_REGISTRY_TOKEN or create {}",
            credentials_path.display()
        ))?;

    // Parse simple format: token = "..."
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            let value = value.trim().trim_matches('"');
            if key == "token" && !value.is_empty() {
                return Ok(value.to_string());
            }
        }
    }

    Err(format!(
        "no 'token' found in {}",
        credentials_path.display()
    ))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from)
}

/// Yank a published version — hides from new resolution.
///
/// Already-locked versions in existing projects are unaffected.
pub fn cmd_yank(pkg_name: &str, version: &str) {
    let token = match load_auth_token() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{}: {}", output::error_label(), e);
            process::exit(1);
        }
    };

    let reg_config = rask_resolve::registry::RegistryConfig::from_env();

    match reg_config.yank(pkg_name, version, &token) {
        Ok(()) => {
            println!("  {} {} {}", "Yanked".green().bold(), pkg_name, version);
            println!("  Existing lock files are unaffected.");
        }
        Err(e) => {
            eprintln!("{}: {}", output::error_label(), e);
            process::exit(1);
        }
    }
}

/// PB9: count the non-public functions whose signatures are inferred.
fn report_inferred_signatures(root: &Path) {
    let found = super::lint::inferred_signatures(root);
    if found.is_empty() {
        return;
    }
    const SHOWN: usize = 2;
    let n = found.len();
    eprintln!(
        "{} [struct.build/PB9]: {n} non-public {}",
        "WARNING".yellow().bold(),
        if n == 1 { "function has an inferred signature" } else { "functions have inferred signatures" },
    );
    eprintln!("   |");
    for (path, line, text) in found.iter().take(SHOWN) {
        let shown = path.strip_prefix(root).unwrap_or(path);
        eprintln!("{}:{line}  {text}", shown.display());
    }
    if n > SHOWN {
        eprintln!("   ... {} more (rask lint --rule idiom/inferred-signature for the full list)", n - SHOWN);
    }
    eprintln!("   |");
    eprintln!("FIX: `rask lint --rule idiom/inferred-signature --fix` writes them, or ignore: this is not a gate.");
}
