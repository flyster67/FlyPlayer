use std::collections::BTreeMap;

#[cfg(unix)]
pub fn list_system_fonts() -> Vec<String> {
    let mut cmd = std::process::Command::new("fc-list");
    cmd.args([":", "family"]);
    run_font_command(cmd, parse_fc_list_output)
}

#[cfg(windows)]
pub fn list_system_fonts() -> Vec<String> {
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "[System.Drawing.Text.InstalledFontCollection]::new().Families.Name",
    ]);
    crate::types::hide_window(&mut cmd);
    run_font_command(cmd, parse_windows_font_output)
}

#[cfg(any(unix, windows))]
fn run_font_command(mut cmd: std::process::Command, parse: fn(&str) -> Vec<String>) -> Vec<String> {
    match cmd.output() {
        Ok(output) if output.status.success() => parse(&String::from_utf8_lossy(&output.stdout)),
        _ => Vec::new(),
    }
}

fn insert_family(fonts: &mut BTreeMap<String, String>, name: &str) {
    let name = name.trim();
    if !name.is_empty() {
        fonts
            .entry(name.to_lowercase())
            .or_insert_with(|| name.to_owned());
    }
}

pub fn parse_fc_list_output(output: &str) -> Vec<String> {
    let mut fonts = BTreeMap::new();
    let mut name = String::new();
    for line in output.lines() {
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => name.push(chars.next().unwrap_or('\\')),
                ',' => {
                    insert_family(&mut fonts, &name);
                    name.clear();
                }
                _ => name.push(ch),
            }
        }
        insert_family(&mut fonts, &name);
        name.clear();
    }
    fonts.into_values().collect()
}

pub fn parse_windows_font_output(output: &str) -> Vec<String> {
    let mut fonts = BTreeMap::new();
    for line in output.lines() {
        insert_family(&mut fonts, line);
    }
    fonts.into_values().collect()
}

pub fn filter_fonts(fonts: &[String], query: &str) -> Vec<String> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return fonts.to_vec();
    }
    fonts
        .iter()
        .filter(|name| name.to_lowercase().contains(&query))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fc_list_splits_only_unescaped_commas() {
        let output = " Zeta, alpha,, ALPHA\nBeta\\, Inc., Foo\\-Bar\\: One, zeta\n , ";
        assert_eq!(
            parse_fc_list_output(output),
            ["alpha", "Beta, Inc.", "Foo-Bar: One", "Zeta"]
        );
    }

    #[test]
    fn windows_keeps_one_family_per_line_and_first_casing() {
        let output = " Zeta\r\n \r\n alpha, Sans \r\nALPHA, SANS\r\nzeta";
        assert_eq!(parse_windows_font_output(output), ["alpha, Sans", "Zeta"]);
    }

    #[test]
    fn filter_matches_substrings_in_original_order() {
        let fonts = ["Z Sans", "Serif", "A SANS Mono"].map(String::from);
        assert_eq!(filter_fonts(&fonts, " aNs "), ["Z Sans", "A SANS Mono"]);
        assert_eq!(filter_fonts(&fonts, " \t"), fonts);
        assert!(filter_fonts(&fonts, "missing").is_empty());
    }
}
