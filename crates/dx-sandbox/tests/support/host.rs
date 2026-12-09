//! Recognise host restrictions before running the Bubblewrap integration tests.

pub fn namespace_setup_denied(stderr: &str) -> bool {
    const NAMESPACE_DENIALS: [&str; 5] = [
        "no permissions to create a new namespace",
        "no permissions to creating new namespace",
        "creating new namespace failed",
        "setting up uid map",
        "setting up gid map",
    ];

    let stderr = stderr.to_ascii_lowercase();

    NAMESPACE_DENIALS.iter().any(|reason| stderr.contains(reason))
        // A nested Nix builder can reach network namespace setup, but be unable
        // to assign the loopback address. Do not mask other loopback errors.
        || stderr.lines().any(|line| {
            line.trim() == "bwrap: loopback: failed rtm_newaddr: operation not permitted"
        })
}
