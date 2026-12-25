use std::ffi::OsString;

use sov_cli::args::try_parse_from;
use sov_cli::clap;
use sov_cli::clap::error::ErrorKind;
use sov_cli::workflows::node::NodeWorkflows;
use sov_test_utils::TestSpec;

#[derive(clap::Parser)]
#[command(name = "sov-cli")]
struct App {
    #[clap(subcommand)]
    workflow: Workflows,
}

#[derive(clap::Subcommand)]
enum Workflows {
    #[clap(subcommand)]
    Node(NodeWorkflows<TestSpec>),
}

fn parse(args: &[&str]) -> Result<App, clap::Error> {
    try_parse_from(args.iter().map(OsString::from))
}

fn parse_error(args: &[&str]) -> clap::Error {
    match parse(args) {
        Ok(_) => panic!("{args:?} should not parse"),
        Err(error) => error,
    }
}

#[test]
fn missing_argument_is_shown_with_its_description() {
    let error = parse_error(&["sov-cli", "node", "get-balance"]);

    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    let message = error.to_string();
    assert!(
        message.contains("  <TOKEN_ID>   The ID of the token to query for\n"),
        "{message}"
    );
    assert!(
        message.contains("Usage: sov-cli node get-balance"),
        "{message}"
    );
}

#[test]
fn descriptions_of_several_missing_arguments_are_aligned() {
    #[derive(Debug, clap::Parser)]
    struct Transfer {
        /// The account to send to
        _to: String,
        _undocumented: String,
        /// The amount to send
        #[arg(long)]
        _amount: u64,
    }

    let args = [OsString::from("transfer")];
    let message = try_parse_from::<Transfer>(args).unwrap_err().to_string();

    assert!(
        message.contains(
            "  --amount <AMOUNT>   The amount to send\n  <TO>                The account to send to\n  <UNDOCUMENTED>\n"
        ),
        "{message}"
    );
}

#[test]
fn other_errors_and_valid_arguments_are_unchanged() {
    let args = ["sov-cli", "node", "no-such-command"];
    let expected = match <App as clap::Parser>::try_parse_from(args) {
        Ok(_) => panic!("{args:?} should not parse"),
        Err(error) => error,
    };
    assert_eq!(parse_error(&args).to_string(), expected.to_string());

    let app = parse(&["sov-cli", "node", "set-url", "http://localhost:12346"]).unwrap();
    let Workflows::Node(workflow) = app.workflow;
    assert!(matches!(workflow, NodeWorkflows::SetUrl { url } if url == "http://localhost:12346"));
}
