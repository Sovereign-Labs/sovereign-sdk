use std::ffi::OsString;

use sov_modules_api::clap::error::{ContextKind, ContextValue, ErrorKind};
use sov_modules_api::clap::{Command, Error, Parser};

/// Parses the process arguments like [`Parser::parse`], and exits on error.
/// If required arguments are missing, the error also shows their descriptions.
pub fn parse<T: Parser>() -> T {
    try_parse_from(std::env::args_os()).unwrap_or_else(|error| error.exit())
}

/// Same as [`parse`], but takes the arguments and returns the error.
/// The first argument is the name of the binary.
pub fn try_parse_from<T: Parser>(args: impl IntoIterator<Item = OsString>) -> Result<T, Error> {
    let args: Vec<OsString> = args.into_iter().collect();
    T::try_parse_from(&args).map_err(|error| describe_missing_args(error, T::command(), &args))
}

fn describe_missing_args(mut error: Error, mut root: Command, args: &[OsString]) -> Error {
    if error.kind() != ErrorKind::MissingRequiredArgument {
        return error;
    }
    let Some(ContextValue::Strings(missing)) = error.get(ContextKind::InvalidArg) else {
        return error;
    };

    // Only the commands along the parsed path are built, as in a normal run.
    let _ = root.try_get_matches_from_mut(args);
    // The missing arguments belong to the innermost subcommand or one of its parents.
    let mut commands = vec![&root];
    for arg in args.iter().skip(1) {
        if let Some(subcommand) = commands[commands.len() - 1].find_subcommand(arg) {
            commands.push(subcommand);
        }
    }
    let help_of = |name: &str| {
        commands
            .iter()
            .rev()
            .flat_map(|command| command.get_arguments())
            .find(|arg| arg.to_string() == name)
            .and_then(|arg| arg.get_help())
            .map(ToString::to_string)
    };

    let width = missing.iter().map(String::len).max().unwrap_or_default();
    let described = missing
        .iter()
        .map(|name| match help_of(name) {
            Some(help) => format!("{name:width$}   {help}"),
            None => name.clone(),
        })
        .collect();
    error.insert(ContextKind::InvalidArg, ContextValue::Strings(described));
    error
}
