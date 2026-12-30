//! Exercise clap's two help paths, including inherited options and widths.
use super::Cli;
use clap::{Command, CommandFactory, error::ErrorKind};
use unicode_width::UnicodeWidthStr;

#[test]
fn short_and_long_help_fit_the_terminal() {
    std::thread::Builder::new()
        .stack_size(super::MAIN_STACK)
        .spawn(|| {
            for width in [80, 100] {
                for (bin, parser) in [
                    ("agentdocker", Cli::command()),
                    ("agentd", agentd::Args::command()),
                    ("agentdocker daemon run", agentd::Args::command()),
                ] {
                    let mut root = parser.bin_name(bin).term_width(width);
                    root.build();
                    check_command(&mut root.clone(), &root, &mut vec![bin], width);
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn check_command<'a>(root: &mut Command, cmd: &'a Command, path: &mut Vec<&'a str>, width: usize) {
    // Disabled on the gated team command and on the daemon run dispatcher.
    // The latter passes its arguments to agentd's own parser, tested above.
    if cmd.is_disable_help_flag_set() {
        return;
    }
    let name = path.join(" ");
    let mut render = |flag| {
        let help = root
            .try_get_matches_from_mut(path.iter().copied().chain([flag]))
            .unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp, "{name} {flag}");
        let text = help.to_string();
        for line in text.lines() {
            assert!(
                line.width() <= width,
                "{name} {flag} exceeds {width}: {line:?}"
            );
        }
        text
    };
    let short = render("-h");
    let short_words = words(&short);
    let long = words(&render("--help"));

    // Metadata such as [default: ...] can continue on another line. The
    // actual summary must appear in full on a single line in the list.
    let summary = |text: &clap::builder::StyledStr| {
        let text = text.to_string();
        assert!(
            text.width() <= 60 && short.lines().any(|line| line.contains(&text)),
            "{name} -h at {width}: summary too long, wrapped or missing: {text:?}"
        );
    };
    let detail = |text: &clap::builder::StyledStr| {
        let text = words(&text.to_string());
        assert!(long.contains(&text), "{name} --help lost {text:?}");
        assert!(
            !short_words.contains(&text),
            "{name} -h shows long help: {text:?}"
        );
    };
    if let Some(about) = cmd.get_long_about() {
        detail(about);
    }
    for arg in cmd.get_arguments() {
        assert!(
            arg.get_env().is_none() || arg.is_hide_env_values_set(),
            "{name} exposes the environment value of {}",
            arg.get_id()
        );
        if arg.is_hide_set() || matches!(arg.get_action(), clap::ArgAction::Help) {
            continue;
        }
        if let Some(text) = arg.get_help() {
            summary(text);
        }
        if let Some(text) = arg.get_long_help() {
            detail(text);
        }
    }
    for sub in cmd.get_subcommands() {
        if let Some(about) = sub.get_about().filter(|_| !sub.is_hide_set()) {
            summary(about);
        }
        // The generated help subcommand redirects to these same parsers.
        if sub.get_name() != "help" {
            path.push(sub.get_name());
            check_command(root, sub, path, width);
            path.pop();
        }
    }
}
