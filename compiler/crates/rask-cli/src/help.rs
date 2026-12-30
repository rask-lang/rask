// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Help text for CLI commands.

use colored::Colorize;
use crate::output;

pub fn print_usage() {
    println!(
        "{} {} - Safety and performance without the pain",
        output::title("Rask"),
        output::version(env!("CARGO_PKG_VERSION"))
    );
    println!();
    println!(
        "{}: {} {} {}",
        output::section_header("Usage"),
        output::command("rask"),
        output::arg("<command>"),
        output::arg("[args]")
    );
    // Everyday first: what a newcomer types in their first hour. The phase
    // dumps are for compiler work and go last.
    let sections: &[(&str, &[(&str, &str, &str)])] = &[
        ("Everyday:", &[
            ("init", "[name]", "Create a new project"),
            ("run", "[file | dir]", "Build and run; no path means this package"),
            ("test", "[file | dir]", "Run the `test` blocks"),
            ("check", "[file | dir]", "Type-check without building"),
            ("fmt", "-w [file | dir]", "Format in place (no -w: print the result)"),
            ("lint", "[file | dir]", "Naming, style and idiom issues"),
            ("explain", "<code>", "Explain an error code, e.g. E0308"),
        ]),
        ("Building:", &[
            ("build", "[dir]", "Build a package"),
            ("compile", "<file>", "Compile one file to an executable"),
            ("clean", "[dir]", "Remove build artifacts"),
            ("targets", "", "List compilation targets"),
            ("bindc", "<file.h>", "Write the Rask binding for a C header"),
        ]),
        ("Packages:", &[
            ("add", "<pkg>", "Add a dependency to rask.toml"),
            ("remove", "<pkg>", "Remove a dependency"),
            ("fetch", "[dir]", "Resolve and validate dependencies"),
            ("update", "[dir]", "Regenerate rask.lock"),
            ("vendor", "[dir]", "Copy deps to vendor/ for offline builds"),
            ("audit", "[dir]", "Check deps for known vulnerabilities"),
            ("manifest", "check | json-schema", "Check rask.toml, or print its JSON Schema"),
            ("migrate", "--to <N>", "Rewrite rask.toml for another schema version"),
            ("publish", "[dir]", "Publish a package to the registry"),
            ("yank", "<pkg> <ver>", "Hide a version from new resolution"),
        ]),
        ("Tools:", &[
            ("watch", "[cmd]", "Re-run a command when files change"),
            ("benchmark", "<file>", "Run the benchmarks in a file"),
            ("api", "[file | dir]", "A module's public API"),
            ("def", "<symbol>", "Where a symbol is declared"),
            ("refs", "<symbol>", "Every use of a symbol"),
            ("outline", "<file>", "A file's items with line numbers"),
            ("rename", "<symbol> <new>", "Rename a symbol everywhere (prints a diff)"),
            ("claims", "[dir]", "A package's claims and their verdicts"),
            ("annotate", "<file | dir>", "Show what the compiler inferred beside the source or a diff"),
            ("unsafe", "<file | dir>", "Report unsafe operations by category"),
            ("mcp", "", "Serve these commands to a coding agent (MCP)"),
            ("test-specs", "[dir]", "Run spec documentation tests"),
            ("stdlib-coverage", "", "Stdlib specs against what exists and runs"),
            ("help", "[agents]", "This help, or the language card for an agent"),
            ("version", "", "Show version"),
        ]),
        ("Compiler phases:", &[
            ("lex", "<file>", "Print tokens"),
            ("parse", "<file>", "Print the AST"),
            ("resolve", "<file>", "Print resolved symbols"),
            ("mono", "<file>", "Dump monomorphized functions and layouts"),
            ("mir", "<file>", "Dump MIR"),
        ]),
    ];
    let width = sections
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .map(|(cmd, args, _)| cmd.len() + if args.is_empty() { 0 } else { args.len() + 1 })
        .max()
        .unwrap_or(0);
    for (title, rows) in sections {
        println!();
        println!("{}", output::section_header(title));
        for (cmd, args, desc) in rows.iter() {
            let plain = cmd.len() + if args.is_empty() { 0 } else { args.len() + 1 };
            let pad = " ".repeat(width - plain + 2);
            if args.is_empty() {
                println!("  {}{pad}{desc}", output::command(cmd));
            } else {
                println!("  {} {}{pad}{desc}", output::command(cmd), output::arg(args));
            }
        }
    }

    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}   Output diagnostics as structured JSON", output::arg("--json"));
    println!("  {} {}  Turn on an opt-in warning: {}", output::arg("--warn"), output::arg("<name>"), rask_ast::allow_names::OPT_IN_WARNINGS.join(", "));
}

pub fn print_help_help() {
    println!("{}", output::section_header("Help"));
    println!();
    println!("Display help information about Rask commands.");
    println!();
    println!("{}: {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("help"));
    println!();
    println!("Shows the main help screen with all available commands.");
    println!();
    println!("{} {} {}  The language and how to work in a Rask project, for a coding agent",
        output::command("rask"),
        output::command("help"),
        output::arg("agents"));
    println!("{} {} {} {}  The AGENTS.md section that points an agent at it",
        output::command("rask"),
        output::command("help"),
        output::arg("agents"),
        output::arg("--snippet"));
    println!();
    println!("{}", output::section_header("Getting Help for Specific Commands:"));
    println!("  {} {} {}  Show help for a specific command",
        output::command("rask"),
        output::arg("<command>"),
        output::arg("--help"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {}            Show main help",
        output::command("rask"),
        output::command("help"));
    println!("  {} {} {}      Show help for lint command",
        output::command("rask"),
        output::command("lint"),
        output::arg("--help"));
    println!("  {} {} {}  Show help for check command",
        output::command("rask"),
        output::command("check"),
        output::arg("-h"));
}

pub fn print_run_help() {
    println!("{}", output::section_header("Run"));
    println!();
    println!("Execute a Rask program.");
    println!();
    println!("Compiles and runs a Rask program.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("run"),
        output::arg("[file.rk | dir] [options] [-- <program args>]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}    Use the interpreter instead of compiling", output::arg("--interp"));
    println!("  {}    Compile and run natively (the default; can't go with --interp)", output::arg("--native"));
    println!("  {}   Build in release mode", output::arg("--release"));
    println!("  {} {}  A profile from the manifest's [profiles] (a directory only)", output::arg("--profile"), output::arg("<name>"));
    println!("  {}   Verbose output", output::arg("--verbose"));
    println!("  {}        Output diagnostics as structured JSON", output::arg("--json"));
    println!("  {}             Pass arguments to the program (after --)", output::arg("--"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}              Compile and run",
        output::command("rask"),
        output::command("run"),
        output::arg("main.rk"));
    println!("  {} {} {} {}   Run via interpreter",
        output::command("rask"),
        output::command("run"),
        output::arg("main.rk"),
        output::arg("--interp"));
    println!("  {} {} {}                  Build and run project",
        output::command("rask"),
        output::command("run"),
        output::arg("."));
    println!("  {} {} {} {} {}   Pass args to program",
        output::command("rask"),
        output::command("run"),
        output::arg("."),
        output::arg("--"),
        output::arg("arg1 arg2"));
}

pub fn print_compile_help() {
    println!("{}", output::section_header("Compile"));
    println!();
    println!("Compile a single .rk file to a native executable.");
    println!("Runs the full pipeline: lex, parse, resolve, typecheck, ownership,");
    println!("monomorphize, MIR lowering, Cranelift codegen, link with runtime.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("compile"),
        output::arg("<file.rk> [-o <output>]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {} {}   Output executable path (default: input stem)", output::arg("-o"), output::arg("<path>"));
    println!("  {}    Print MIR before codegen (debug codegen issues)", output::arg("--dump-mir"));
    println!("  {}        Output diagnostics as structured JSON", output::arg("--json"));
    println!();
    println!("{}", output::section_header("Debugging:"));
    println!("  {} prints the MIR for all functions. Use to verify", output::arg("--dump-mir"));
    println!("  that calls, locals, and types are correct before codegen.");
    println!("  {} turns null-deref segfaults into panics", output::arg("RASK_RUNTIME_CHECKS=1"));
    println!("  with messages at runtime.");
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}           Produces ./main",
        output::command("rask"),
        output::command("compile"),
        output::arg("main.rk"));
    println!("  {} {} {} {} {}  Produces ./app",
        output::command("rask"),
        output::command("compile"),
        output::arg("main.rk"),
        output::arg("-o"),
        output::arg("app"));
}

pub fn print_build_help() {
    println!("{}", output::section_header("Build"));
    println!();
    println!("Build a Rask package. Discovers .rk files, compiles, and links.");
    println!("Output goes to build/<profile>/.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("build"),
        output::arg("[directory] [options]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}          Build with release profile", output::arg("--release"));
    println!("  {} {}  Build with a profile from the manifest's [profiles]", output::arg("--profile"), output::arg("<name>"));
    println!("  {} {} Cross-compile for target", output::arg("--target"), output::arg("<triple>"));
    println!("  {}           Bypass all caching (build script + compilation)", output::arg("--force"));
    println!("  {} Leave out features marked `default: true`", output::arg("--no-default-features"));
    println!("  {} {}       Verbose output", output::arg("-v"), output::arg("--verbose"));
    println!();
    println!("If no directory is specified, builds the current directory.");
    println!("Use {} to see available targets.", "rask targets".cyan());
}

pub fn print_targets_help() {
    println!("{}", output::section_header("Targets"));
    println!();
    println!("List available cross-compilation targets with tier info.");
    println!();
    println!("{}: {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("targets"));
    println!();
    println!("Targets are organized into three tiers:");
    println!("  {} Tested in CI, guaranteed to work", "Tier 1:".yellow().bold());
    println!("  {} Builds successfully, best-effort support", "Tier 2:".yellow());
    println!("  {} Community-maintained", "Tier 3:".dimmed());
    println!();
    println!("Use with: {} {} {}",
        output::command("rask"),
        output::command("build"),
        output::arg("--target <triple>"));
}

pub fn print_clean_help() {
    println!("{}", output::section_header("Clean"));
    println!();
    println!("Remove build artifacts.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("clean"),
        output::arg("[directory] [--all]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Also clean global cache entries for this project", output::arg("--all"));
}

pub fn print_add_help() {
    println!("{}", output::section_header("Add"));
    println!();
    println!("Add a dependency to rask.toml.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("add"),
        output::arg("<package> [version] [options]"));
    println!();
    println!("Without a version, the registry's newest stable release is added as `^` of it.");
    println!("rask.lock is updated afterwards; if that fails, rask.toml is left as it was.");
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}              Add to [dev-dependencies] (test dependencies)", output::arg("--dev"));
    println!("  {}            Add to [build-dependencies] (build script dependencies)", output::arg("--build"));
    println!("  {} {}     Add to a feature's tables", output::arg("--feature"), output::arg("<name>"));
    println!("  {} {}         Local path dependency", output::arg("--path"), output::arg("<dir>"));
    println!("  {} {}          Git dependency, with {} or {}", output::arg("--git"), output::arg("<url>"), output::arg("--rev <rev>"), output::arg("--branch <name>"));
    println!("  {} {}        Turn on the dependency's features", output::arg("--with"), output::arg("<a,b>"));
    println!("  {} {}       Grant capabilities without asking (net, read, write, exec, ffi, ...)", output::arg("--allow"), output::arg("<a,b>"));
    println!("  {} {}      Only for one target, e.g. linux", output::arg("--target"), output::arg("<os>"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}             Add latest version",
        output::command("rask"),
        output::command("add"),
        output::arg("http"));
    println!("  {} {} {} {}     Add with version",
        output::command("rask"),
        output::command("add"),
        output::arg("http"),
        output::arg("\"^2.0\""));
    println!("  {} {} {} {}    Add dev dependency",
        output::command("rask"),
        output::command("add"),
        output::arg("mock"),
        output::arg("--dev"));
}

pub fn print_remove_help() {
    println!("{}", output::section_header("Remove"));
    println!();
    println!("Remove a dependency from rask.toml.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("remove"),
        output::arg("<package>"));
}

pub fn print_watch_help() {
    println!("{}", output::section_header("Watch"));
    println!();
    println!("Watch .rk files and rask.toml for changes, re-running a command.");
    println!("Default: runs `rask check` (type-check only, fastest feedback).");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("watch"),
        output::arg("[command] [--no-clear]"));
    println!();
    println!("{}", output::section_header("Commands:"));
    println!("  {}    Type-check on change (default)", output::arg("check"));
    println!("  {}    Build on change", output::arg("build"));
    println!("  {}     Run tests on change", output::arg("test"));
    println!("  {}      Build and run on change", output::arg("run"));
    println!("  {}     Lint on change", output::arg("lint"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Don't clear terminal on each rebuild", output::arg("--no-clear"));
}

pub fn print_test_help() {
    println!("{}", output::section_header("Test"));
    println!();
    println!("Compile and run tests natively.");
    println!("Accepts a single file or a project directory.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("test"),
        output::arg("[file.rk | dir] [-f <pattern>]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}     Run on the interpreter instead of compiling (single file only)", output::arg("--interp"));
    println!("  {}       Output as structured JSON", output::arg("--json"));
    println!("  {} {} Filter tests by name pattern", output::arg("-f"), output::arg("<pattern>"));
    println!("  {}     Write each failing `expect_text` call's actual text into the source", output::arg("--update"));
    println!("  {}        Deterministic sim runtime: seeded task order, virtual clock", output::arg("--sim"));
    println!("  {} {}     Sim seed to run or replay", output::arg("--seed"), output::arg("<n>"));
    println!("  {} {}    Run each test under n seeds", output::arg("--seeds"), output::arg("<n>"));
    println!("  {} Keep searching after a test fails", output::arg("--keep-going"));
    println!("  {} {} Fail a sim test that runs longer than n scheduling steps", output::arg("--max-steps"), output::arg("<n>"));
    println!("  {} {} Write one test's sim schedule, step by step, as JSON", output::arg("--trace"), output::arg("<file>"));
    println!("  {}   Print the tests' MIR to stderr instead of running them", output::arg("--dump-mir"));
    println!("  {} {} Lower for another target (with --dump-mir)", output::arg("--target"), output::arg("<name>"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}        Run all tests in file",
        output::command("rask"),
        output::command("test"),
        output::arg("tests.rk"));
    println!("  {} {} {}                Run all tests in project",
        output::command("rask"),
        output::command("test"),
        output::arg("."));
    println!("  {} {} {} {} {}  Filter tests by pattern",
        output::command("rask"),
        output::command("test"),
        output::arg("tests.rk"),
        output::arg("-f"),
        output::arg("parse"));
}

pub fn print_benchmark_help() {
    println!("{}", output::section_header("Benchmark"));
    println!();
    println!("Run benchmarks from a file or directory. Compiles natively by default.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("benchmark"),
        output::arg("<file.rk | dir/> [-f <pattern>]"));
    println!();
    println!("When given a directory, discovers all .rk files and runs their benchmarks.");
    println!("If a matching .c file exists, compiles it as a C baseline and shows ratios.");
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}       Output as structured JSON", output::arg("--json"));
    println!("  {}     Run a file's benchmarks on the interpreter", output::arg("--interp"));
    println!("  {} {} Filter benchmarks by name pattern", output::arg("-f"), output::arg("<pattern>"));
    println!("  {} {}  Save results as a baseline", output::arg("--save"), output::arg("<file>"));
    println!("  {} {} Compare against a saved baseline", output::arg("--compare"), output::arg("<file>"));
    println!("  {}  Compile C baselines with -O0 (fair Cranelift comparison)", output::arg("--baseline-O0"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}        Run one benchmark file",
        output::command("rask"),
        output::command("benchmark"),
        output::arg("bench.rk"));
    println!("  {} {} {}  Run suite with C comparison",
        output::command("rask"),
        output::command("benchmark"),
        output::arg("benchmarks/micro/"));
    println!("  {} {} {} {} {}         Save baseline",
        output::command("rask"),
        output::command("benchmark"),
        output::arg("benchmarks/micro/"),
        output::arg("--save"),
        output::arg("base.json"));
    println!("  {} {} {} {} {}      Detect regressions",
        output::command("rask"),
        output::command("benchmark"),
        output::arg("benchmarks/micro/"),
        output::arg("--compare"),
        output::arg("base.json"));
}

pub fn print_test_specs_help() {
    println!("{}", output::section_header("Test Specs"));
    println!();
    println!("Validate code examples in spec documentation. Runs parser on all");
    println!("code blocks and checks for staleness based on git commit dates.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("test-specs"),
        output::arg("[directory]"));
    println!();
    println!("If no directory is specified, tests the 'specs' directory.");
}

pub fn print_stdlib_coverage_help() {
    println!("{}", output::section_header("Stdlib Coverage"));
    println!();
    println!("Compare each stdlib spec's `<!-- surface -->` blocks against stdlib/*.rk.");
    println!("A promised function is covered when it's declared public with the same");
    println!("signature, has a body, and a suite program green on both backends calls it.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("stdlib-coverage"),
        output::arg("[--specs dir] [--suite dir] [--gaps]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}   Spec directory (default specs/stdlib)", output::arg("--specs"));
    println!("  {}   Programs that count as exercising a function (default tests/suite)", output::arg("--suite"));
    println!("  {}    One `<spec-id> <item> <GAP>` line per gap, for the gate", output::arg("--gaps"));
}

pub fn print_fmt_help() {
    println!("{}", output::section_header("Format"));
    println!();
    println!("Format Rask source files according to standard style.");
    println!("Prints the formatted source unless -w writes it back. With -w or --check and");
    println!("no path, works on the package in the current directory; with neither, reads stdin.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("fmt"),
        output::arg("[file.rk | dir]... [-w] [--check]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}       Write formatted output back to file(s) in place", output::arg("-w, --write"));
    println!("  {}     Check if files are formatted without modifying", output::arg("--check"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}          Preview formatted output",
        output::command("rask"),
        output::command("fmt"),
        output::arg("main.rk"));
    println!("  {} {} {} {}     Format a file in place",
        output::command("rask"),
        output::command("fmt"),
        output::arg("-w"),
        output::arg("main.rk"));
    println!("  {} {} {} {}       Format all files in directory",
        output::command("rask"),
        output::command("fmt"),
        output::arg("-w"),
        output::arg("src/"));
    println!("  {} {} {} {}  Check formatting",
        output::command("rask"),
        output::command("fmt"),
        output::arg("main.rk"),
        output::arg("--check"));
    println!("  cat main.rk | {} {} {}          Format from stdin",
        output::command("rask"),
        output::command("fmt"),
        output::arg(""));
}

pub fn print_mcp_help() {
    println!("{}", output::section_header("MCP"));
    println!();
    println!("Serve the compiler to a coding agent's harness over the Model Context Protocol:");
    println!("JSON-RPC on stdin and stdout. It does nothing until a harness starts it.");
    println!();
    println!("{}: {} {}", "Usage".yellow(), output::command("rask"), output::command("mcp"));
    println!();
    println!("{}", output::section_header("Tools:"));
    println!("  {}         Type-check a file or package; diagnostics as JSON", output::arg("check"));
    println!("  {}  Run a package's claims; verdicts as JSON", output::arg("build_claims"));
    println!("  {}       Explain an error code", output::arg("explain"));
    println!("  {}           A module's public API as JSON", output::arg("api"));
    println!("  {}      The language card and how to work in a Rask project", output::arg("briefing"));
    println!();
    println!("Each tool runs one `rask` command and answers with what it printed. The server");
    println!("writes no files; applying a fix is left to the harness.");
    println!();
    println!("A harness config entry looks like:");
    println!("  {{ \"command\": \"rask\", \"args\": [\"mcp\"] }}");
}

pub fn print_claims_help() {
    println!("{}", output::section_header("Claims"));
    println!();
    println!("A package's claims (claims.rk, the sources under [claims], the stdlib's laws),");
    println!("run the way a build runs them, with each one's verdict.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("claims"),
        output::arg("[dir] [--since <rev> | --mutate]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Commits since <rev> that changed a claim and code it reaches", output::arg("--since <rev>"));
    println!("  {}        Change the code claims reach in small ways; report changes no claim notices", output::arg("--mutate"));
    println!("  {}  Fail every claim that held without being checked for every input", output::arg("--claims=strict"));
    println!("  {}  Run sampled claims on N more seeds", output::arg("--claim-seeds N"));
    println!("  {}          Verdicts as JSON", output::arg("--json"));
    println!();
    println!("`--since` and `--mutate` exit 1 when they find something, so CI can gate on them.");
}

pub fn print_navigate_help(cmd: &str) {
    let (title, usage, about) = match cmd {
        "def" => ("Def", "<symbol> [--path DIR] [--json]", "Print where a symbol is declared, its doc comment and its declaration."),
        "refs" => ("Refs", "<symbol> [--path DIR] [--json]", "List every use of a symbol, the declaration first. Uses in test code end in [test];\nan interface method's group is listed together, other members marked [via Type]."),
        "outline" => ("Outline", "<file.rk> [--json]", "List a file's top-level items with line numbers, methods indented."),
        _ => ("Rename", "<symbol> <new> [--path DIR] [--write] [--keep-wire]", "Rename a symbol everywhere in the project and print the diff. The result is\ntype-checked first, and every renamed use must still mean what it meant."),
    };
    println!("{}", output::section_header(title));
    println!();
    println!("{about}");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command(cmd), output::arg(usage));
    println!();
    println!("A symbol is named as `rask api` prints it (`parse`, `Parser.next`, `lexer.Token`),");
    println!("or by position, `file:line:col`, which is the only way to name a local.");
    println!();
    println!("{}", output::section_header("Options:"));
    if cmd != "outline" {
        println!("  {}  The project to load (default: the current directory)", output::arg("--path DIR"));
    }
    if cmd == "rename" {
        println!("  {}     Apply the edits instead of printing them", output::arg("--write"));
        println!("  {} Keep a field's or variant's encoded key with @rename(\"old\")", output::arg("--keep-wire"));
    } else {
        println!("  {}      Output as JSON", output::arg("--json"));
    }
}

pub fn print_api_help() {
    println!("{}", output::section_header("API"));
    println!();
    println!("Show a module's public API including structs, functions, and enums.");
    println!("Accepts a single file or a directory (shows API for all .rk files recursively).");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("api"),
        output::arg("[file.rk | dir] [--all | --write]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}     Show all items including private ones", output::arg("--all"));
    println!("  {}   Write the package's public API to rask.api at its root, one", output::arg("--write"));
    println!("            line per item, subpackages included. Commit it: `rask check`");
    println!("            fails when it's stale, and `rask publish` requires it.");
    println!("  {}   Output as structured JSON", output::arg("--json"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}        Show public API",
        output::command("rask"),
        output::command("api"),
        output::arg("module.rk"));
    println!("  {} {} {}            Show API for all files in directory",
        output::command("rask"),
        output::command("api"),
        output::arg("src/"));
    println!("  {} {} {} {}  Show all items",
        output::command("rask"),
        output::command("api"),
        output::arg("module.rk"),
        output::arg("--all"));
}

pub fn print_lint_help() {
    println!("{}", output::section_header("Lint"));
    println!();
    println!("Check Rask code for naming conventions, style issues, and idiom violations.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("lint"),
        output::arg("[file.rk | directory]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}           Output as structured JSON", output::arg("--json"));
    println!("  {} {}     Run specific lint rule(s)", output::arg("--rule"), output::arg("<pattern>"));
    println!("  {} {} Exclude specific rule(s)", output::arg("--exclude"), output::arg("<pattern>"));
    println!("  {}            Write every fix that needs no choice; list the rest", output::arg("--fix"));
    println!("  {}         Fail on warnings too (for CI)", output::arg("--strict"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}           Lint a file",
        output::command("rask"),
        output::command("lint"),
        output::arg("main.rk"));
    println!("  {} {} {}            Lint all files in directory",
        output::command("rask"),
        output::command("lint"),
        output::arg("src/"));
    println!("  {} {} {} {} {}  Run only naming rules",
        output::command("rask"),
        output::command("lint"),
        output::arg("main.rk"),
        output::arg("--rule"),
        output::arg("naming/*"));
    println!("  {} {} {} {} {} {}  Write inferred signatures",
        output::command("rask"),
        output::command("lint"),
        output::arg("src/"),
        output::arg("--rule"),
        output::arg("idiom/inferred-signature"),
        output::arg("--fix"));
}

pub fn print_explain_help() {
    println!("{}", output::section_header("Explain"));
    println!();
    println!("Display detailed information about a compiler error code.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("explain"),
        output::arg("<ERROR_CODE>"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}     Explain error E0308",
        output::command("rask"),
        output::command("explain"),
        output::arg("E0308"));
}

pub fn print_lex_help() {
    println!("{}", output::section_header("Lex"));
    println!();
    println!("Tokenize a Rask source file and display the token stream.");
    println!("First phase of compilation - converts source text into tokens.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("lex"),
        output::arg("<file.rk>"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Output tokens as structured JSON", output::arg("--json"));
}

pub fn print_parse_help() {
    println!("{}", output::section_header("Parse"));
    println!();
    println!("Parse a Rask source file and display the abstract syntax tree.");
    println!("Second phase of compilation - builds AST from tokens.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("parse"),
        output::arg("<file.rk>"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Output AST as structured JSON", output::arg("--json"));
}

pub fn print_resolve_help() {
    println!("{}", output::section_header("Resolve"));
    println!();
    println!("Resolve names and build symbol table for a Rask source file.");
    println!("Third phase of compilation - links names to declarations.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("resolve"),
        output::arg("<file.rk>"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Output symbols as structured JSON", output::arg("--json"));
}

pub fn print_typecheck_help() {
    println!("{}", output::section_header("Check"));
    println!();
    println!("Type-check a file or a package without building it.");
    println!("With no path, checks the package in the current directory.");
    println!("A package with a rask.api file fails when its public API no longer matches");
    println!("it; `rask api --write` accepts the change.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("check"),
        output::arg("[file.rk | dir]"));
    println!();
    println!("Alias: {} {}",
        output::command("rask"),
        output::command("typecheck"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Output type information as structured JSON", output::arg("--json"));
    println!("  {}  Print the type table and expression types", output::arg("--verbose, -v"));
}

pub fn print_annotate_help() {
    println!("{}", output::section_header("Annotate"));
    println!();
    println!("Show what the compiler knows and the source doesn't say: values moved");
    println!("into calls, what escaping closures carry, the copies an untyped function");
    println!("was checked at, and effects. Read-only; the code must check first.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("annotate"),
        output::arg("<file.rk | dir> [--diff <rev>] [--all] [--json]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Annotate the change against a git revision, with a drift", output::arg("--diff <rev>"));
    println!("                section for unchanged lines whose meaning changed");
    println!("  {}         Also show reading aids such as [pure]", output::arg("--all"));
    println!("  {}        Output annotations as structured JSON", output::arg("--json"));
}

pub fn print_unsafe_help() {
    println!("{}", output::section_header("Unsafe Report"));
    println!();
    println!("Report all unsafe operations in Rask source files, grouped by category.");
    println!("Accepts a single file or a directory.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("unsafe"),
        output::arg("<file.rk | dir>"));
    println!();
    println!("{}", output::section_header("Categories:"));
    println!("  Pointer Dereference, Pointer Dereference (write), Pointer Arithmetic,");
    println!("  Pointer Method, Extern Call, Unsafe Function Call, Transmute, Union Field Access");
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Output unsafe report as structured JSON", output::arg("--json"));
}

pub fn print_mono_help() {
    println!("{}", output::section_header("Mono"));
    println!();
    println!("Monomorphize a Rask source file — eliminate generics and compute layouts.");
    println!("Runs pipeline: lex → parse → resolve → typecheck → ownership → monomorphize,");
    println!("then prints reachable functions with struct/enum memory layouts.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("mono"),
        output::arg("<file.rk>"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Output monomorphization results as structured JSON", output::arg("--json"));
}

pub fn print_mir_help() {
    println!("{}", output::section_header("MIR"));
    println!();
    println!("Lower a Rask source file to MIR (mid-level intermediate representation).");
    println!("Runs full pipeline: lex → parse → resolve → typecheck → ownership →");
    println!("monomorphize → MIR lowering, then prints the control-flow graph.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("mir"),
        output::arg("<file.rk>"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}  Output MIR as structured JSON", output::arg("--json"));
    println!("  {}  Each function as lowering made it, before any pass:", output::arg("--before-passes"));
    println!("                   what the ownership check reads");
}

pub fn print_init_help() {
    println!("{}", output::section_header("Init"));
    println!();
    println!("Create a new Rask project with rask.toml, main.rk, and .gitignore.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("init"),
        output::arg("[name] [--agents]"));
    println!();
    println!("If a name is given, creates a new directory.");
    println!("If no name, initializes in the current directory.");
    println!("{} also adds a Rask section to AGENTS.md, for projects that use coding agents.",
        output::arg("--agents"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {} {}    Create new project in my-app/",
        output::command("rask"),
        output::command("init"),
        output::arg("my-app"));
    println!("  {} {}              Initialize current directory",
        output::command("rask"),
        output::command("init"));
}

pub fn print_fetch_help() {
    println!("{}", output::section_header("Fetch"));
    println!();
    println!("Resolve and validate all dependencies declared in rask.toml.");
    println!("Checks version constraints, validates path deps exist,");
    println!("infers capabilities, and updates rask.lock.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("fetch"),
        output::arg("[directory] [--verbose]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {} {} Verbose output", output::arg("-v"), output::arg("--verbose"));
    println!();
    println!("{}", output::section_header("Examples:"));
    println!("  {} {}          Fetch in current directory",
        output::command("rask"),
        output::command("fetch"));
    println!("  {} {} {}  Verbose output",
        output::command("rask"),
        output::command("fetch"),
        output::arg("-v"));
}

pub fn print_manifest_help() {
    println!("{}", output::section_header("Manifest"));
    println!();
    println!("Check rask.toml against the rask-package schema, or print that schema");
    println!("as JSON Schema for editors (Taplo and the plugins built on it).");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("manifest"), output::arg("check [dir]"));
    println!("       {} {} {}", output::command("rask"), output::command("manifest"), output::arg("json-schema"));
}

pub fn print_migrate_help() {
    println!("{}", output::section_header("Migrate"));
    println!();
    println!("Rewrite rask.toml for another version of the rask-package schema, newer");
    println!("or older. A downgrade that would lose information is refused.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("migrate"), output::arg("--to <N> [dir]"));
}

pub fn print_vendor_help() {
    println!("{}", output::section_header("Vendor"));
    println!();
    println!("Copy all registry dependencies to vendor/ for offline builds.");
    println!("Requires a rask.lock — run `rask fetch` first.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("vendor"),
        output::arg("[directory] [--verbose]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {} {} Verbose output", output::arg("-v"), output::arg("--verbose"));
    println!();
    println!("After vendoring, add `vendor-dir = \"vendor\"` under [package] in rask.toml");
    println!("to resolve dependencies from the vendor directory.");
}

pub fn print_publish_help() {
    println!("{}", output::section_header("Publish"));
    println!();
    println!("Publish a package to the registry.");
    println!("Runs check + test, builds a reproducible tarball, and uploads.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("publish"),
        output::arg("[directory] [--dry-run] [--verbose]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {}    Show what would be published without uploading", output::arg("--dry-run"));
    println!("  {} {} Verbose output", output::arg("-v"), output::arg("--verbose"));
    println!();
    println!("{}", output::section_header("Requirements:"));
    println!("  rask.toml must have `description` and `license` under [package].");
    println!("  Packages with path dependencies cannot be published.");
    println!("  rask.api must exist and match the public API (`rask api --write`).");
    println!("  Auth token via RASK_REGISTRY_TOKEN or ~/.rask/credentials.");
}

pub fn print_yank_help() {
    println!("{}", output::section_header("Yank"));
    println!();
    println!("Hide a published version from new dependency resolution.");
    println!("Existing lock files that pin this version are unaffected.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("yank"),
        output::arg("<package> <version>"));
    println!();
    println!("Auth token via RASK_REGISTRY_TOKEN or ~/.rask/credentials.");
}

pub fn print_audit_help() {
    println!("{}", output::section_header("Audit"));
    println!();
    println!("Check dependencies for known vulnerabilities.");
    println!("Reads exact versions from rask.lock and queries the advisory database.");
    println!();
    println!("{}: {} {} {}", "Usage".yellow(),
        output::command("rask"),
        output::command("audit"),
        output::arg("[directory] [--ignore CVE-ID] [--db path]"));
    println!();
    println!("{}", output::section_header("Options:"));
    println!("  {} {} Ignore a specific advisory", output::arg("--ignore"), output::arg("<CVE-ID>"));
    println!("  {}     {}  Use a local advisory database (offline)", output::arg("--db"), output::arg("<path>"));
    println!("  {} {} Verbose output", output::arg("-v"), output::arg("--verbose"));
    println!();
    println!("Returns non-zero exit code if vulnerabilities are found (CI-friendly).");
}
