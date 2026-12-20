use std::ffi::OsString;
use std::io::{self, Write};
use std::time::Duration;

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rand::fill;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url, redirect::Policy};

const USAGE: &str = "Usage: yorishiro login https://yorishiro.example";

#[derive(serde::Deserialize)]
struct ExchangeResponse {
    access_token: String,
}

/// How long one exchange with the API may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) async fn run(
    mut args: impl Iterator<Item = OsString>,
) -> Result<(), Box<dyn std::error::Error>> {
    let origin = args.next().ok_or(USAGE)?;
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    if origin == "--help" || origin == "-h" {
        writeln!(
            io::stdout(),
            "{USAGE}\nPrints a Bearer token valid for up to 15 minutes to stdout."
        )?;
        return Ok(());
    }
    let origin = Url::parse(origin.to_str().ok_or(USAGE)?)?;
    if origin.scheme() != "https"
        || !origin.username().is_empty()
        || origin.password().is_some()
        || origin.query().is_some()
        || origin.fragment().is_some()
        || origin.path() != "/"
    {
        return Err(USAGE.into());
    }

    let mut random = [0; 32];
    fill(&mut random).map_err(|_| "could not generate a login verifier")?;
    let verifier = URL_SAFE_NO_PAD.encode(random);
    let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
    let mut browser = origin.join("/auth/cli/login")?;
    browser.set_fragment(Some(&format!("challenge={challenge}")));
    writeln!(
        io::stderr(),
        "Open in your browser:\n{browser}\nPaste the one-time code:"
    )?;
    let mut code = String::new();
    io::stdin().read_line(&mut code)?;
    if code.trim().len() != 48 {
        return Err("expected the one-time code from the browser".into());
    }

    let response = Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()?
        .post(origin.join("/auth/cli/token")?)
        .json(&serde_json::json!({"code": code.trim(), "verifier": verifier}))
        .send()
        .await?
        .error_for_status()?;
    let token = response.json::<ExchangeResponse>().await?;
    writeln!(io::stdout(), "{}", token.access_token)?;
    Ok(())
}
