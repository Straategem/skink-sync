//! Include / exclude rules.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use super::config::Filters;

pub struct Compiled {
    ex_name: GlobSet,
    ex_path: GlobSet,
    in_name: GlobSet,
    in_path: GlobSet,
    has_include: bool,
    max_size: u64,
    newer_than: Option<i64>,
}

fn build(patterns: &[String]) -> Result<(GlobSet, GlobSet), String> {
    let mut names = GlobSetBuilder::new();
    let mut paths = GlobSetBuilder::new();
    let ci = cfg!(any(windows, target_os = "macos"));
    for raw in patterns {
        let p = raw.trim();
        if p.is_empty() || p.starts_with('#') {
            continue;
        }
        let p = p.trim_end_matches('/');
        let glob = |s: &str| {
            GlobBuilder::new(s)
                .case_insensitive(ci)
                .literal_separator(false)
                .build()
                .map_err(|e| format!("Invalid pattern \"{raw}\": {e}"))
        };
        if p.contains('/') {
            paths.add(glob(p.trim_start_matches('/'))?);
        } else {
            names.add(glob(p)?);
        }
    }
    Ok((names.build().map_err(|e| e.to_string())?, paths.build().map_err(|e| e.to_string())?))
}

impl Compiled {
    pub fn new(f: &Filters) -> Result<Self, String> {
        let (ex_name, ex_path) = build(&f.exclude)?;
        let (in_name, in_path) = build(&f.include)?;
        let has_include = f.include.iter().any(|s| !s.trim().is_empty() && !s.trim().starts_with('#'));
        let newer_than = if f.modified_within_days > 0 {
            let now = super::util::to_nanos(std::time::SystemTime::now());
            Some(now - f.modified_within_days as i64 * 86_400 * 1_000_000_000)
        } else {
            None
        };
        Ok(Self { ex_name, ex_path, in_name, in_path, has_include, max_size: f.max_size_mb * 1024 * 1024, newer_than })
    }

    pub fn exclude_dir(&self, rel: &str, name: &str) -> bool {
        self.ex_name.is_match(name) || self.ex_path.is_match(rel)
    }

    /// Excluded by name/path rules (symmetric on both sides).
    pub fn exclude_file(&self, rel: &str, name: &str) -> bool {
        if self.ex_name.is_match(name) || self.ex_path.is_match(rel) {
            return true;
        }
        self.has_include && !(self.in_name.is_match(name) || self.in_path.is_match(rel))
    }

    /// Excluded by size/date rules. These can differ between the two sides, so such
    /// files are reported as "ignored" rather than missing.
    pub fn exclude_attr(&self, size: u64, mtime: i64) -> bool {
        (self.max_size > 0 && size > self.max_size) || self.newer_than.is_some_and(|t| mtime < t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let f = Compiled::new(&Filters {
            exclude: vec!["*.tmp".into(), "node_modules".into(), "build/**".into()],
            include: vec![],
            max_size_mb: 1,
            modified_within_days: 0,
        })
        .unwrap();
        assert!(f.exclude_file("a/b/x.tmp", "x.tmp"));
        assert!(!f.exclude_file("a/b/x.txt", "x.txt"));
        assert!(f.exclude_dir("src/node_modules", "node_modules"));
        assert!(f.exclude_file("build/out/a.o", "a.o"));
        assert!(f.exclude_attr(2 * 1024 * 1024, 0));
    }
}
