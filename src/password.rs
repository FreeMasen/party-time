//! Optional passwords: a guest can set one on `/me` and sign in with their
//! email and it. Stored as Argon2id hashes (PHC strings); never the password.

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};

/// Shortest and longest passwords taken, in characters. The cap keeps a
/// huge paste from tying up a thread hashing it.
pub const MIN_CHARS: usize = 8;
pub const MAX_CHARS: usize = 4096;

/// Wrong passwords in a row before an account stops taking its password
/// for `LOCK_FOR` (email and link sign-in still work).
pub const TRIES: i64 = 10;
pub const LOCK_FOR: jiff::SignedDuration = jiff::SignedDuration::from_mins(15);

/// Slow on purpose: call from a blocking thread.
pub fn hash(password: &str) -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| anyhow::anyhow!("no random numbers for a salt: {e}"))?;
    let salt =
        SaltString::encode_b64(&bytes).map_err(|e| anyhow::anyhow!("encoding a salt: {e}"))?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("hashing a password: {e}"))?
        .to_string())
}

/// Whether `password` matches `stored` (from `hash`). With no stored hash
/// (unknown email, or no password set) it still does the work, so the
/// answer takes as long either way.
pub fn verify(password: &str, stored: Option<&str>) -> bool {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let dummy = DUMMY.get_or_init(|| hash("not anyone's password").unwrap_or_default());
    let Ok(parsed) = PasswordHash::new(stored.unwrap_or(dummy)) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
        && stored.is_some()
}

/// Why a new password can't be used, if it can't.
pub fn problem(password: &str, confirm: &str) -> Option<String> {
    let n = password.chars().count();
    if n < MIN_CHARS {
        Some(format!("Use at least {MIN_CHARS} characters."))
    } else if n > MAX_CHARS {
        Some(format!("Use at most {MAX_CHARS} characters."))
    } else if password != confirm {
        Some("The two passwords don't match. Type the same one in both boxes.".into())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_check_out() {
        let h = hash("correct horse").unwrap();
        assert!(h.starts_with("$argon2id$"));
        assert!(verify("correct horse", Some(&h)));
        assert!(!verify("wrong horse", Some(&h)));
        assert!(!verify("correct horse", None));
        assert!(!verify("anything", Some("not a hash")));
        assert_eq!(
            problem("short", "short").as_deref(),
            Some("Use at least 8 characters.")
        );
        assert!(problem("long enough", "long enougj").is_some());
        assert!(problem("long enough", "long enough").is_none());
    }

    #[test]
    #[ignore = "timing, run by hand"]
    fn long_passwords_hash_fast_enough() {
        for n in [8, 1024, 4096] {
            let p = "x".repeat(n);
            let start = std::time::Instant::now();
            let h = hash(&p).unwrap();
            assert!(verify(&p, Some(&h)));
            eprintln!("{n} chars: hash + verify {:?}", start.elapsed());
        }
    }
}
