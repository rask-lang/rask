// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Build profiles (`struct.build/PR1`–`PR4`): the two built-ins and the
//! ones a root manifest declares, resolved to the settings a build uses.

use crate::decl::ProfileDecl;

/// How hard the backend and the C compiler optimize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptLevel {
    None,
    Speed,
    Size,
}

impl OptLevel {
    pub fn parse(s: &str) -> Option<OptLevel> {
        match s {
            "none" => Some(OptLevel::None),
            "speed" => Some(OptLevel::Speed),
            "size" => Some(OptLevel::Size),
            _ => None,
        }
    }

    /// The manifest's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            OptLevel::None => "none",
            OptLevel::Speed => "speed",
            OptLevel::Size => "size",
        }
    }

    /// The C compiler flag.
    pub fn cflag(self) -> &'static str {
        match self {
            OptLevel::None => "-O0",
            OptLevel::Speed => "-O2",
            OptLevel::Size => "-Os",
        }
    }
}

/// A resolved profile: every setting known.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Profile {
    /// `debug`, `release` or a declared name; the build directory and
    /// `cfg.profile` use it.
    pub name: String,
    /// The chain ends at `release` (`struct.build/PR3`): test blocks are
    /// stripped and dev-dependencies left out.
    pub release: bool,
    pub opt: OptLevel,
    pub debug_info: bool,
    /// Unsafe pointer checks and the C runtime's assertions.
    pub checks: bool,
    pub strip: bool,
    /// Built for the deterministic simulator (sim.md): the C runtime gets
    /// `-DRASK_SIM`, and codegen keeps every atomic a runtime call, since
    /// each call is a point where the seed may switch tasks. Never declared
    /// in a manifest; `rask test --sim` and the claims runner set it.
    pub sim: bool,
}

impl Profile {
    pub fn debug() -> Profile {
        Profile { name: "debug".into(), release: false, opt: OptLevel::None, debug_info: true, checks: true, strip: false, sim: false }
    }

    pub fn release() -> Profile {
        Profile { name: "release".into(), release: true, opt: OptLevel::Speed, debug_info: false, checks: false, strip: false, sim: false }
    }

    fn builtin(name: &str) -> Option<Profile> {
        match name {
            "debug" => Some(Profile::debug()),
            "release" => Some(Profile::release()),
            _ => None,
        }
    }

    /// Resolve `name` against the root manifest's profiles.
    pub fn resolve(name: &str, decls: &[ProfileDecl]) -> Result<Profile, String> {
        let mut chain: Vec<&ProfileDecl> = Vec::new();
        let mut at = name;
        let base = loop {
            let decl = decls.iter().find(|d| d.name == at);
            if let Some(base) = Profile::builtin(at) {
                if let Some(d) = decl {
                    if let Some(parent) = &d.inherits {
                        return Err(format!(
                            "profiles.{at}: `{at}` is built in and inherits from nothing; remove `inherits = \"{parent}\"`"
                        ));
                    }
                    chain.push(d);
                }
                break base;
            }
            let Some(decl) = decl else {
                return Err(match chain.last() {
                    None => {
                        let mut known: Vec<String> = vec!["`debug`".into(), "`release`".into()];
                        for d in decls {
                            if Profile::builtin(&d.name).is_none() {
                                known.push(format!("`{}`", d.name));
                            }
                        }
                        format!("no profile `{name}`; pick one of {}", known.join(", "))
                    }
                    Some(child) => format!(
                        "profiles.{}.inherits: `{at}` is not a profile; name `debug`, `release` or a profile in [profiles]",
                        child.name
                    ),
                });
            };
            if let Some(i) = chain.iter().position(|d| d.name == decl.name) {
                let mut names: Vec<&str> = chain[i..].iter().map(|d| d.name.as_str()).collect();
                names.push(&decl.name);
                return Err(format!(
                    "profiles.{}.inherits: profiles inherit from each other in a circle: {}",
                    decl.name,
                    names.join(" -> ")
                ));
            }
            chain.push(decl);
            at = decl.inherits.as_deref().unwrap_or("debug");
        };
        let mut p = base;
        for decl in chain.iter().rev() {
            if let Some(o) = decl.opt_level {
                p.opt = o;
            }
            if let Some(d) = decl.debug_info {
                p.debug_info = d;
            }
            if let Some(c) = decl.checks {
                p.checks = c;
            }
            if let Some(s) = decl.strip {
                p.strip = s;
            }
        }
        p.name = name.to_string();
        Ok(p)
    }

    /// Every problem in a root manifest's profiles, each once.
    pub fn check_all(decls: &[ProfileDecl]) -> Vec<String> {
        let mut errors: Vec<String> = Vec::new();
        for d in decls {
            if !is_profile_name(&d.name) {
                errors.push(format!(
                    "`{}` can't name a profile: a name is a lowercase letter followed by lowercase letters, digits, `-` and `_`, because it names the build's directory under `build/`",
                    d.name.escape_debug()
                ));
            }
            if let Err(e) = Profile::resolve(&d.name, decls) {
                if !errors.contains(&e) {
                    errors.push(e);
                }
            }
        }
        errors
    }
}

/// A profile name names a directory under `build/`, so it can't hold a path
/// separator, a dot or nothing at all (`struct.build/PR2`).
fn is_profile_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-' | '_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(name: &str, inherits: Option<&str>) -> ProfileDecl {
        ProfileDecl { name: name.into(), inherits: inherits.map(str::to_string), ..Default::default() }
    }

    #[test]
    fn a_chain_takes_the_nearest_setting() {
        let decls = vec![
            ProfileDecl { opt_level: Some(OptLevel::Size), strip: Some(true), ..decl("embedded", Some("release")) },
            ProfileDecl { debug_info: Some(true), strip: Some(false), ..decl("embedded-dbg", Some("embedded")) },
        ];
        let p = Profile::resolve("embedded-dbg", &decls).unwrap();
        assert_eq!(
            p,
            Profile {
                name: "embedded-dbg".into(),
                release: true,
                opt: OptLevel::Size,
                debug_info: true,
                checks: false,
                strip: false,
                sim: false,
            }
        );
    }

    #[test]
    fn no_inherits_means_debug() {
        let p = Profile::resolve("fast", &[ProfileDecl { opt_level: Some(OptLevel::Speed), ..decl("fast", None) }]).unwrap();
        assert!(!p.release);
        assert!(p.checks);
        assert_eq!(p.opt, OptLevel::Speed);
    }

    #[test]
    fn a_declared_builtin_changes_what_inherits_it() {
        let decls = vec![
            ProfileDecl { checks: Some(true), ..decl("release", None) },
            ProfileDecl { strip: Some(true), ..decl("small", Some("release")) },
        ];
        assert!(Profile::resolve("release", &decls).unwrap().checks);
        let small = Profile::resolve("small", &decls).unwrap();
        assert!(small.checks && small.strip && small.release);
    }

    #[test]
    fn bad_profiles_are_reported() {
        assert!(Profile::resolve("nope", &[]).unwrap_err().contains("no profile `nope`"));
        let errors = Profile::check_all(&[
            decl("a", Some("ghost")),
            decl("b", Some("c")),
            decl("c", Some("b")),
            decl("debug", Some("release")),
        ]);
        assert_eq!(errors.len(), 4, "{errors:?}");
        assert!(errors[0].contains("profiles.a.inherits: `ghost` is not a profile"));
        assert!(errors[1].contains("in a circle: b -> c -> b"));
        assert!(errors[2].contains("in a circle: c -> b -> c"));
        assert!(errors[3].contains("`debug` is built in"));
    }

    #[test]
    fn a_name_has_to_be_a_plain_directory_name() {
        let decls = vec![decl("../../escaped", Some("release")), decl("", None), decl(".cache", None), decl("release-safe_2", Some("release"))];
        let errors = Profile::check_all(&decls);
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].starts_with("`../../escaped` can't name a profile"), "{errors:?}");
        assert!(errors.iter().all(|e| !e.contains("release-safe_2")), "{errors:?}");
    }
}
