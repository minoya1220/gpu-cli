//! Translate known provider failure signatures once, without exposing secrets.
#[cfg(test)]
mod tests;
use crate::error::{Error, ExitCode, Result};
use crate::process::{Output, RunError};

/// Translate a gcloud result. Never relay its output: diagnostics can
/// contain credentials or URLs. `next` is the recovery command to suggest.
pub(crate) fn gcp(result: std::result::Result<Output, RunError>, next: &str) -> Result<String> {
    let output = match result {
        Ok(output) if output.code == 0 => return Ok(output.stdout.trim().into()),
        Ok(output) => output,
        Err(RunError::Denied(message)) => return Err(Error::status(ExitCode::NotSetup, message)),
        Err(RunError::NotFound) => {
            return Err(
                Error::status(ExitCode::NotSetup, "Install the Google Cloud CLI")
                    .next("gpu setup --provider gcp"),
            )
        }
        Err(RunError::TimedOut) => {
            return Err(Error::timeout("Google Cloud timed out. Completion unverified").next(next))
        }
        Err(_) => return Err(Error::msg("Could not run Google Cloud CLI").next(next)),
    };
    let detail = format!("{} {}", output.stdout, output.stderr).to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| detail.contains(word));
    let error = if has(&["quota"]) {
        Error::msg("Google Cloud quota is exhausted").rejected()
    } else if has(&["capacity", "resource_exhausted", "no more"]) {
        Error::status(ExitCode::NoCapacity, "No TPU capacity in this zone").rejected()
    } else if has(&["permission", "forbidden"]) {
        Error::msg("Google Cloud denied access. Check project IAM and enabled APIs").rejected()
    } else if has(&[
        "login",
        "unauthenticated",
        "invalid_grant",
        "credential",
        "reauth",
    ]) {
        return Err(
            Error::status(ExitCode::AuthExpired, "Sign in to Google Cloud")
                .next("gcloud auth login"),
        );
    } else if has(&["not_found", "not found"]) {
        Error::status(ExitCode::NotFound, "Google Cloud resource was not found").rejected()
    } else {
        Error::unavailable(
            "Google Cloud request failed; provider may be temporarily unavailable. Completion unverified",
        )
    };
    Err(error.next(next))
}

/// Modal's private helper reports exception kinds, not human message signatures.
pub(crate) fn modal(kind: &str, detail: &str) -> Error {
    let detail = crate::redact::redact_text(detail);
    let code = match kind {
        "MissingToken" => ExitCode::NotSetup,
        "AuthError" => ExitCode::AuthExpired,
        // A rejected GPU/image request or account billing prerequisite is not
        // expired authentication or scarce capacity. Keep the helper's fixed,
        // non-secret guidance and classify this as a usage/request rejection.
        "InvalidError" => return Error::usage(detail),
        "ResourceExhaustedError" | "SchedulingTimeout" => ExitCode::NoCapacity,
        // The image was still building or pulling: a readiness timeout, not
        // a capacity shortage.
        "ImageBuildTimeout" => ExitCode::WaitTimeout,
        "NotFoundError" => ExitCode::NotFound,
        "InstanceLost" => ExitCode::InstanceLost,
        "CleanupUnverified" => ExitCode::CleanupUnverified,
        "CommandTimeout" => ExitCode::CommandTimeout,
        _ => return Error::msg(detail),
    };
    Error::status(code, detail)
}

/// The one mapping from a refused Vast API request to an error: the HTTP
/// status first, then Vast's error slug, then the wording of its message for
/// refusals that carry no slug. `detail` is Vast's message, already redacted.
pub(crate) fn vast(status: u16, error: &str, detail: &str, create: bool) -> Error {
    let lower = format!("{error} {detail}").to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let with_detail = |code, summary: &str, next: &str| {
        if detail.is_empty() {
            Error::status(code, summary).next(next)
        } else {
            Error::status(code, format!("{summary}: {detail}")).next_line(next)
        }
    };
    let capacity = || {
        with_detail(
            ExitCode::NoCapacity,
            "Vast has no capacity for this offer",
            "gpu up with another --gpu model or --offer ID",
        )
    };
    if status == 429 {
        return Error::unavailable(
            "Vast rate-limited the request (HTTP 429: too many API requests)",
        )
        .throttled();
    }
    // Vast answers a wrong or revoked key with 404 and `auth_error` on every
    // call, so this comes before 404 can mean a missing offer or instance.
    if status == 401
        || error == "auth_error"
        || has(&["invalid api key", "invalid_api_key", "not authenticated"])
    {
        let reason = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        return Error::status(
            ExitCode::AuthExpired,
            format!(
                "Vast authentication failed or expired{reason}\n{}",
                crate::vast::api::KEY_REMEDY
            ),
        )
        .next_line("gpu setup --provider vast");
    }
    // 410 is the `cancel_unavail` refusal; 404 on a create is a missing offer.
    if error == "no_such_ask" || status == 410 || (create && status == 404) {
        return capacity();
    }
    if has(&[
        "no capacity",
        "no longer available",
        "offer not available",
        "offer does not exist",
        "no such offer",
        "no such ask",
        "no_such_ask",
        "not rentable",
    ]) {
        return capacity();
    }
    if status == 404 || has(&["no such instance", "instance not found"]) {
        return with_detail(ExitCode::NotFound, "Vast instance was not found", "gpu ls");
    }
    if status >= 500 {
        return Error::unavailable(if create {
            format!("Vast failed to create (HTTP {status}); completion unverified. An instance may be billing. Check: gpu ls before retrying.")
        } else {
            format!("Vast is temporarily unavailable (HTTP {status}). Retry: gpu ls")
        });
    }
    let what = if create {
        "Vast did not create the instance"
    } else {
        "Vast refused the request"
    };
    Error::msg(if detail.is_empty() {
        format!("{what} (HTTP {status})")
    } else {
        format!("{what} (HTTP {status}): {detail}")
    })
}
