//! rscode ships Liquid Glass as an environment theme (upstream's `<userdata>/themes` folder) and
//! makes it the environment's default theme once, the way upstream's `t3 theme` CLI does. Clients
//! adopt a default once per set time, so a theme the user picks later in Settings sticks.

use serde_json::Value;
use std::path::Path;

pub const ID: &str = "liquid-glass";
const FILE: &str = include_str!("../../themes/liquid-glass.json");

/// Call before the server starts, with the rscode home. The bundled file always wins, so it tracks
/// fork updates; customise a copy under another name.
pub fn seed(home: &Path) -> std::io::Result<()> {
    let userdata = home.join("userdata");
    let theme = userdata.join("themes").join(format!("{ID}.json"));
    if std::fs::read_to_string(&theme).ok().as_deref() != Some(FILE) {
        crate::catalog::write_private(&theme, FILE.as_bytes())?;
    }

    // A marker, not the settings, says it was done: clearing the default removes both keys.
    let marker = home.join("desktop").join("liquid-glass-default-set");
    if marker.exists() {
        return Ok(());
    }
    let settings = userdata.join("settings.json");
    let mut value = match std::fs::read_to_string(&settings) {
        // Upstream reads lenient JSON; leave a file serde cannot parse alone.
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(value) => value,
            Err(_) => return Ok(()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Default::default()),
        Err(e) => return Err(e),
    };
    let Some(object) = value.as_object_mut() else { return Ok(()) };
    let non_empty = |key: &str| object.get(key).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    // An empty set time with an empty theme means no default was ever chosen (useDefaultTheme.ts).
    if !non_empty("defaultTheme") && !non_empty("defaultThemeSetAt") {
        object.insert("defaultTheme".into(), ID.into());
        object.insert("defaultThemeSetAt".into(), iso_utc(now_ms()).into());
        crate::catalog::write_private(&settings, format!("{}\n", serde_json::to_string_pretty(&value)?).as_bytes())?;
    }
    crate::catalog::write_private(&marker, b"")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// `Date.prototype.toISOString` format; the web client compares these set times as strings.
fn iso_utc(ms: i64) -> String {
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp rscode home with its userdata folder.
    fn temp_home(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rscode-theme-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("userdata")).unwrap();
        dir
    }

    fn write_settings(home: &Path, text: &str) {
        std::fs::write(home.join("userdata/settings.json"), text).unwrap();
    }

    fn settings(home: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(home.join("userdata/settings.json")).unwrap()).unwrap()
    }

    #[test]
    fn iso_matches_to_iso_string() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso_utc(1_765_100_000_123), "2025-12-07T09:33:20.123Z");
        assert_eq!(iso_utc(4_102_444_799_999), "2099-12-31T23:59:59.999Z");
    }

    #[test]
    fn fresh_home_gets_the_theme_and_the_default() {
        let home = temp_home("fresh");
        seed(&home).unwrap();
        assert_eq!(std::fs::read_to_string(home.join("userdata/themes/liquid-glass.json")).unwrap(), FILE);
        let s = settings(&home);
        assert_eq!(s["defaultTheme"], ID);
        assert!(s["defaultThemeSetAt"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn keeps_other_settings_and_sets_the_default_only_once() {
        let home = temp_home("once");
        write_settings(&home, r#"{"enableAssistantStreaming":true}"#);
        seed(&home).unwrap();
        let first = settings(&home);
        assert_eq!(first["enableAssistantStreaming"], true);
        assert_eq!(first["defaultTheme"], ID);
        // `t3 theme` clears the default by removing both keys: still never set again.
        write_settings(&home, r#"{"enableAssistantStreaming":true}"#);
        seed(&home).unwrap();
        assert!(settings(&home).get("defaultTheme").is_none());
    }

    #[test]
    fn respects_an_existing_default_and_unparseable_settings() {
        let home = temp_home("respect");
        write_settings(&home, r#"{"defaultTheme":"ocean"}"#);
        seed(&home).unwrap();
        assert_eq!(settings(&home)["defaultTheme"], "ocean");

        let home = temp_home("lenient");
        let lenient = "{\n  // comment\n  \"defaultTheme\": \"\",\n}\n";
        write_settings(&home, lenient);
        seed(&home).unwrap();
        assert_eq!(std::fs::read_to_string(home.join("userdata/settings.json")).unwrap(), lenient);
        assert!(!home.join("desktop/liquid-glass-default-set").exists(), "retried once the file parses");
    }

    #[test]
    fn refreshes_a_stale_theme_file() {
        let home = temp_home("stale");
        std::fs::create_dir_all(home.join("userdata/themes")).unwrap();
        std::fs::write(home.join("userdata/themes/liquid-glass.json"), "{}").unwrap();
        seed(&home).unwrap();
        assert_eq!(std::fs::read_to_string(home.join("userdata/themes/liquid-glass.json")).unwrap(), FILE);
    }

    #[test]
    fn bundled_theme_is_a_valid_environment_theme() {
        let theme: Value = serde_json::from_str(FILE).unwrap();
        assert_eq!(theme["version"], 1);
        assert_eq!(theme["name"], "Liquid Glass");
        assert!(theme.get("id").is_none(), "environment themes take their id from the file name");
        for colors in [&theme["colors"], &theme["variants"]["light"]] {
            for value in colors.as_object().unwrap().values() {
                assert!(value.as_str().unwrap().len() <= 64, "EnvironmentThemeColors caps values at 64 chars");
            }
        }
    }
}
