//! What the server commands do around the server itself: the start-up text, the first
//! admin token, the health check, the backup and where the master key lives.

pub mod admin_token;
pub mod backup;
pub mod banner;
pub mod health;
pub mod master_key;

/// `YYYYMMDDTHHMMSSZ` for unix seconds, UTC: a time stamp fit for a file name on every
/// system.
pub fn utc_stamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", tod / 3600, tod % 3600 / 60, tod % 60)
}

/// The proleptic Gregorian date `days` after 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// A base URL given to `serve` (`--public-url`, `--admin-url` or their variables), checked
/// like the `public_url` setting; trailing slashes are dropped. `name` says where it came
/// from in the error.
pub fn base_url(name: &str, value: &str) -> anyhow::Result<String> {
    let trimmed = value.trim().trim_end_matches('/');
    crate::validate::public_url(trimmed).map_err(|e| anyhow::anyhow!("{name} {}", e.reason))?;
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamps() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(1_733_580_000), "20241207T140000Z");
        assert_eq!(utc_stamp(951_825_599), "20000229T115959Z");
        assert_eq!(utc_stamp(1_798_761_599), "20261231T235959Z");
    }

    #[test]
    fn base_urls() {
        assert_eq!(base_url("--admin-url", "https://gate.example.org/").unwrap(), "https://gate.example.org");
        assert_eq!(base_url("--admin-url", "http://10.0.0.2:8081").unwrap(), "http://10.0.0.2:8081");
        for bad in ["gate.example.org", "ftp://x", "http://u:p@x", "http://x/?a=b", ""] {
            let e = base_url("POOLGATE_ADMIN_URL", bad).unwrap_err().to_string();
            assert!(e.starts_with("POOLGATE_ADMIN_URL "), "{e}");
            assert!(!e.contains("u:p"), "{e}");
        }
    }
}
