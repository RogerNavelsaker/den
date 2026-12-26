//! Parsing and rendering for `den pkg search`. Every hit is a copy-pasteable `<alias>.<pkg>` ref.

use std::collections::BTreeMap;

use serde_json::{json, Value};

/// Flake URLs for multiverse inputs carry `multiverse` in their name.
pub fn is_multiverse_url(url: &str) -> bool {
    url.contains("multiverse")
}

/// Alias of the first multiverse `[inputs]` entry, defaulting to `nx`.
pub fn multiverse_alias(inputs: &BTreeMap<String, String>) -> String {
    inputs
        .iter()
        .find(|(_, url)| is_multiverse_url(url))
        .map_or("nx", |(alias, _)| alias.as_str())
        .to_string()
}

/// `<alias>.<q>` where `<alias>` is a configured input: returns `(alias, q)`.
pub fn qualified_query<'a>(query: &'a str, inputs: &BTreeMap<String, String>) -> Option<(&'a str, &'a str)> {
    let (alias, q) = query.split_once('.')?;
    inputs.contains_key(alias).then_some((alias, q))
}

/// `nix` system double for this host, used for multiverse attribute paths.
pub fn system_attr() -> String {
    let arch = std::env::consts::ARCH;
    let os = if std::env::consts::OS == "macos" { "darwin" } else { std::env::consts::OS };
    format!("{arch}-{os}")
}

/// Drops `@rev` / `^output` selectors from a package ref.
pub fn strip_pkg_selector(p: &str) -> &str {
    let p = p.split('^').next().unwrap_or(p);
    p.split('@').next().unwrap_or(p)
}

/// The `@rev` / `@daysBehind:..` selector of a package ref, if any (without any `^output`).
pub fn pkg_selector_rev(p: &str) -> Option<&str> {
    let p = p.split('^').next().unwrap_or(p);
    p.split_once('@').map(|(_, r)| r).filter(|r| !r.is_empty())
}

#[derive(Debug, PartialEq)]
pub enum NixTarget {
    /// `<url>#<attr>` flake installable.
    Installable(String),
    /// Nix expression for `nix run --impure --expr`.
    Expr(String),
}

#[derive(Debug, PartialEq)]
pub struct RunPlan {
    /// `mvs run` spec; `None` when mvs cannot express the request (`^output`, `daysBehind`, non-multiverse).
    pub mvs_spec: Option<String>,
    pub nix: NixTarget,
}

/// Plans `den pkg run <[alias.]name[@rev][^output]>`; `inputs` URLs are already lock-resolved.
pub fn plan_run(package: &str, inputs: &BTreeMap<String, String>) -> Result<RunPlan, String> {
    let (base, output) = match package.split_once('^') {
        Some((b, o)) => (b, Some(o)),
        None => (package, None),
    };
    let (pkg_ref, rev) = match base.split_once('@') {
        Some((b, r)) => (b, Some(r).filter(|r| !r.is_empty())),
        None => (base, None),
    };
    if pkg_ref.starts_with("pkgs.") { return Err("pkgs.* package references are unsupported; use a configured input or an unqualified name".into()); }
    let qualified = crate::nix::split_pkg_ref(pkg_ref).filter(|(a, _)| inputs.contains_key(*a));
    let mv_alias = inputs.values().any(|u| is_multiverse_url(u)).then(|| multiverse_alias(inputs));
    let (alias, name) = match (qualified, &mv_alias) {
        (Some((a, n)), _) => (Some(a.to_string()), n),
        (None, Some(a)) => (Some(a.clone()), pkg_ref),
        (None, None) if !pkg_ref.contains('.') => (None, pkg_ref),
        (None, None) => {
            let a = pkg_ref.split(['.', ':']).next().unwrap_or(pkg_ref);
            return Err(format!("unknown input '{a}' in '{package}'; see 'den input list'"));
        }
    };
    if alias.as_deref().is_some_and(|a| !crate::nix::is_valid_nix_ident(a))
        || !name.split('.').all(crate::nix::is_valid_nix_ident)
        || output.is_some_and(|o| !crate::nix::is_valid_nix_ident(o)) {
        return Err(format!("invalid package identifier in '{package}'"));
    }
    if rev.is_some() && alias.as_ref().is_none_or(|a| !is_multiverse_url(&inputs[a])) {
        return Err(format!("cannot pin revision on non-multiverse package '{package}'"));
    }
    if name.is_empty() {
        return Err(format!("empty package name in '{package}'"));
    }
    let Some(alias) = alias else {
        let out = output.map(|o| format!("^{o}")).unwrap_or_default();
        return Ok(RunPlan { mvs_spec: None, nix: NixTarget::Installable(format!("nixpkgs#{name}{out}")) });
    };
    let url = &inputs[&alias];
    if !is_multiverse_url(url) {
        let out = output.map(|o| format!("^{o}")).unwrap_or_default();
        return Ok(RunPlan { mvs_spec: None, nix: NixTarget::Installable(format!("{url}#{name}{out}")) });
    }
    let is_days = rev.is_some_and(|r| r.starts_with("daysBehind:"));
    let mvs_spec = (output.is_none() && !is_days).then(|| match rev {
        Some(r) => format!("{name}@{r}"),
        None => name.to_string(),
    });
    let expr = crate::nix::pkg_expr_slow(package, "m", name, rev, output, true)?;
    let nix = NixTarget::Expr(format!(
        "let m = (builtins.getFlake {}).multiverse.${{builtins.currentSystem}}; in {expr}",
        crate::nix::nix_str_escape(url)
    ));
    Ok(RunPlan { mvs_spec, nix })
}

#[derive(Debug, PartialEq)]
pub struct PkgInfo {
    pub version: String,
    pub outputs: Vec<String>,
    pub description: String,
    pub homepage: Vec<String>,
}

/// Parses `{ version, outputs, meta: { description, homepage } }`; `homepage` may be a string or an array.
pub fn parse_pkg_info(json_text: &str) -> Result<PkgInfo, String> {
    let v: Value = serde_json::from_str(json_text).map_err(|e| format!("unparseable package metadata: {e}"))?;
    let meta = v.get("meta").unwrap_or(&Value::Null);
    let strings = |x: Option<&Value>| -> Vec<String> {
        match x {
            Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
            Some(Value::Array(a)) => a.iter().filter_map(|i| i.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        }
    };
    Ok(PkgInfo {
        version: str_field(&v, "version"),
        outputs: strings(v.get("outputs")),
        description: str_field(meta, "description"),
        homepage: strings(meta.get("homepage")),
    })
}

#[derive(Debug, PartialEq)]
pub struct Hit {
    pub alias: String,
    pub attr: String,
    pub version: String,
    /// `status` for mvs hits, `description` for `nix search` hits.
    pub extra_key: &'static str,
    pub extra: String,
}

impl Hit {
    pub fn reference(&self) -> String {
        format!("{}.{}", self.alias, self.attr)
    }
}

/// `nix search --json` emits `{ "<flake>#<legacyPackages.<system>.<attr>>": { "version", "description", "pname" } }`.
pub fn parse_nix_search(json_text: &str, alias: &str) -> Result<Vec<Hit>, String> {
    let map: serde_json::Map<String, Value> =
        serde_json::from_str(json_text).map_err(|e| format!("unparseable nix search output: {e}"))?;
    Ok(map
        .iter()
        .map(|(key, val)| Hit {
            alias: alias.to_string(),
            attr: nix_attr(key),
            version: str_field(val, "version"),
            extra_key: "description",
            extra: str_field(val, "description"),
        })
        .collect())
}

/// `mvs query search --json` emits `{ "matches": [{ "attr", "version", "gone": bool, ... }], ... }`.
/// A bare array of the same items is also accepted. `gone` maps to `status`: false is `current`, true is `gone`.
pub fn parse_mvs_search(json_text: &str, alias: &str) -> Result<Vec<Hit>, String> {
    let root: Value = serde_json::from_str(json_text).map_err(|e| format!("unparseable mvs search output: {e}"))?;
    let items = match &root {
        Value::Object(obj) => obj.get("matches").and_then(Value::as_array),
        Value::Array(arr) => Some(arr),
        _ => None,
    }
    .ok_or("unparseable mvs search output: no matches array")?;
    Ok(items
        .iter()
        .map(|item| {
            let attr = ["attr", "name", "pname"]
                .iter()
                .map(|k| str_field(item, k))
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            Hit {
                alias: alias.to_string(),
                attr,
                version: str_field(item, "version"),
                extra_key: "status",
                extra: mvs_status(item),
            }
        })
        .collect())
}

fn mvs_status(item: &Value) -> String {
    if let Some(status) = item.get("status").and_then(Value::as_str) {
        return status.to_string();
    }
    match item.get("gone").and_then(Value::as_bool) {
        Some(true) => "gone".to_string(),
        Some(false) => "current".to_string(),
        None => String::new(),
    }
}

/// Drops the flake prefix and `legacyPackages.<system>.` / `packages.<system>.` so
/// `nixpkgs#legacyPackages.x86_64-linux.ripgrep` becomes `ripgrep`.
fn nix_attr(key: &str) -> String {
    let path = key.rsplit_once('#').map_or(key, |(_, p)| p);
    let mut parts = path.split('.');
    match parts.next() {
        Some("legacyPackages" | "packages") => {
            parts.next();
            parts.collect::<Vec<_>>().join(".")
        }
        _ => path.to_string(),
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

pub fn render_json(hits: &[Hit]) -> String {
    let matches: Vec<Value> = hits
        .iter()
        .map(|h| {
            json!({
                "ref": h.reference(),
                "alias": h.alias,
                "attr": h.attr,
                "version": h.version,
                h.extra_key: h.extra,
            })
        })
        .collect();
    json!({ "schema_version": 1, "matches": matches }).to_string()
}

/// Piped stdout: one `<alias>.<pkg>` per line, so `den pkg search rg | head -1 | xargs den pkg add` works.
pub fn render_plain(hits: &[Hit]) -> String {
    hits.iter().map(|h| format!("{}\n", h.reference())).collect()
}

/// TTY stdout: aligned `<alias>.<pkg>  <version>  <status|description>` columns.
pub fn render_table(hits: &[Hit]) -> String {
    let refs: Vec<String> = hits.iter().map(Hit::reference).collect();
    let ref_w = refs.iter().map(String::len).max().unwrap_or(0);
    let ver_w = hits.iter().map(|h| h.version.len()).max().unwrap_or(0);
    hits.iter()
        .zip(&refs)
        .map(|(h, r)| format!("{}\n", format!("{r:<ref_w$}  {:<ver_w$}  {}", h.version, h.extra).trim_end()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkg_info_accepts_string_or_array_homepage() {
        let a = parse_pkg_info(r#"{"version":"1.2","outputs":["out","dev"],"meta":{"description":"d","homepage":"https://x"}}"#).unwrap();
        assert_eq!(a.outputs, ["out", "dev"]);
        assert_eq!(a.homepage, ["https://x"]);
        let b = parse_pkg_info(r#"{"meta":{"homepage":["https://a","https://b"]}}"#).unwrap();
        assert_eq!(b.homepage, ["https://a", "https://b"]);
        assert_eq!(b.version, "");
        assert!(parse_pkg_info("nope").is_err());
    }

    #[test]
    fn selectors_are_stripped() {
        assert_eq!(strip_pkg_selector("nx.hello@abc1234"), "nx.hello");
        assert_eq!(strip_pkg_selector("nx.openssl^dev"), "nx.openssl");
        assert_eq!(strip_pkg_selector("nx.openssl@abc^dev"), "nx.openssl");
        assert_eq!(strip_pkg_selector("nx.hello^dev"), "nx.hello");
        assert_eq!(strip_pkg_selector("hello^dev"), "hello");
    }

    #[test]
    fn mvs_hits_become_alias_refs() {
        let raw = r#"{"matches":[{"attr":"ripgrep","date":"2026-12-16","gone":false,"label":"x","version":"16.0.0"}],"pattern":"ripgrep","truncated":false}"#;
        let hits = parse_mvs_search(raw, "nx").unwrap();
        assert_eq!(hits[0].reference(), "nx.ripgrep");
        assert_eq!(hits[0].version, "16.0.0");
        assert_eq!(hits[0].extra, "current");
        let json: Value = serde_json::from_str(&render_json(&hits)).unwrap();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["matches"][0]["ref"], "nx.ripgrep");
        assert_eq!(json["matches"][0]["alias"], "nx");
        assert_eq!(json["matches"][0]["attr"], "ripgrep");
        assert_eq!(json["matches"][0]["version"], "16.0.0");
        assert_eq!(json["matches"][0]["status"], "current");
    }

    #[test]
    fn mvs_gone_flag_maps_to_status_and_bare_array_still_parses() {
        let raw = r#"{"matches":[{"attr":"old","version":"1","gone":true},{"attr":"live","version":"2","gone":false}]}"#;
        let hits = parse_mvs_search(raw, "nx").unwrap();
        assert_eq!(hits[0].extra, "gone");
        assert_eq!(hits[1].extra, "current");
        let bare = parse_mvs_search(r#"[{"attr":"fd","version":"10","status":"old"}]"#, "nx").unwrap();
        assert_eq!(bare[0].extra, "old");
    }

    #[test]
    fn nix_hits_strip_flake_and_system_and_use_description() {
        let raw = r#"{"nixpkgs#legacyPackages.x86_64-linux.ripgrep":{"version":"14.1.0","description":"fast grep"}}"#;
        let hits = parse_nix_search(raw, "nixpkgs").unwrap();
        assert_eq!(hits[0].reference(), "nixpkgs.ripgrep");
        let json: Value = serde_json::from_str(&render_json(&hits)).unwrap();
        assert_eq!(json["matches"][0]["ref"], "nixpkgs.ripgrep");
        assert_eq!(json["matches"][0]["description"], "fast grep");
        assert!(json["matches"][0].get("status").is_none());
    }

    #[test]
    fn nix_hits_strip_packages_system_prefix() {
        assert_eq!(nix_attr("self#packages.x86_64-linux.tool"), "tool");
        assert_eq!(nix_attr("self#packages.x86_64-linux.sub.tool"), "sub.tool");
    }

    #[test]
    fn selector_rev_is_extracted() {
        assert_eq!(pkg_selector_rev("nx.hello@abc1234^dev"), Some("abc1234"));
        assert_eq!(pkg_selector_rev("nx.hello^dev"), None);
        assert_eq!(pkg_selector_rev("nx.hello"), None);
    }

    #[test]
    fn plain_output_is_one_ref_per_line() {
        let hits = parse_mvs_search(
            r#"{"matches":[{"attr":"ripgrep","version":"1"},{"attr":"ripgrep-all","version":"2"}]}"#,
            "nx",
        )
        .unwrap();
        assert_eq!(render_plain(&hits), "nx.ripgrep\nnx.ripgrep-all\n");
    }

    #[test]
    fn table_puts_ref_first_and_aligns_columns() {
        let hits = parse_mvs_search(
            r#"{"matches":[{"attr":"ripgrep","version":"16.0.0","gone":false},{"attr":"fd","version":"10","status":"old"}]}"#,
            "nx",
        )
        .unwrap();
        assert_eq!(render_table(&hits), "nx.ripgrep  16.0.0  current\nnx.fd       10      old\n");
    }

    #[test]
    fn unparseable_output_is_an_error() {
        assert!(parse_mvs_search("not json", "nx").is_err());
        assert!(parse_mvs_search(r#"{"pattern":"x"}"#, "nx").is_err());
        assert!(parse_nix_search("[]", "nixpkgs").is_err());
    }

    fn inputs() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("nx".to_string(), "github:o/multiverse".to_string()),
            ("np".to_string(), "github:NixOS/nixpkgs".to_string()),
        ])
    }

    #[test]
    fn multiverse_alias_picks_multiverse_input_or_defaults_to_nx() {
        assert_eq!(multiverse_alias(&inputs()), "nx");
        let mut only_nixpkgs = inputs();
        only_nixpkgs.remove("nx");
        assert_eq!(multiverse_alias(&only_nixpkgs), "nx");
        let renamed = BTreeMap::from([("mv".to_string(), "github:o/multiverse".to_string())]);
        assert_eq!(multiverse_alias(&renamed), "mv");
    }

    #[test]
    fn qualified_query_requires_configured_alias() {
        assert_eq!(qualified_query("np.ripgrep", &inputs()), Some(("np", "ripgrep")));
        assert_eq!(qualified_query("python3.12", &inputs()), None);
        assert_eq!(qualified_query("ripgrep", &inputs()), None);
    }

    #[test]
    fn plan_run_multiverse_uses_mvs_then_expr() {
        let inputs = BTreeMap::from([("nx".to_string(), "github:x/multiverse".to_string())]);
        let p = plan_run("nx.hello@abc", &inputs).unwrap();
        assert_eq!(p.mvs_spec.as_deref(), Some("hello@abc"));
        let NixTarget::Expr(x) = p.nix else { panic!() };
        assert!(x.contains("m.at \"abc\"") && !x.contains("fast.") && !x.contains("_denFast"));
        let p = plan_run("nx.hello^out", &inputs).unwrap();
        let NixTarget::Expr(x) = p.nix else { panic!() };
        assert!(x.contains("m.tip.hello.out") && !x.contains("fast.") && !x.contains("_denFast"));
        let p = plan_run("nx.hello@daysBehind:3:2026-01-02", &inputs).unwrap();
        let NixTarget::Expr(x) = p.nix else { panic!() };
        assert!(x.contains("m.daysBehind") && !x.contains("fast.") && !x.contains("_denFast"));
        // unqualified dotted name resolves against the multiverse input
        let p = plan_run("jetbrains.idea", &inputs).unwrap();
        assert_eq!(p.mvs_spec.as_deref(), Some("jetbrains.idea"));
    }

    #[test]
    fn plan_run_output_and_days_behind_skip_mvs() {
        let inputs = BTreeMap::from([("nx".to_string(), "github:x/multiverse".to_string())]);
        assert_eq!(plan_run("nx.hello^dev", &inputs).unwrap().mvs_spec, None);
        assert_eq!(plan_run("nx.hello@daysBehind:3:2026-01-02", &inputs).unwrap().mvs_spec, None);
    }

    #[test]
    fn run_rejects_invalid_identifiers_and_non_multiverse_revisions() {
        let inputs = BTreeMap::from([("nixpkgs".to_string(), "github:NixOS/nixpkgs".to_string())]);
        for package in ["hello@abc", "nixpkgs.hello@abc", "nixpkgs.hello;evil", "nixpkgs.hello^bad!", "pkgs.hello"] {
            assert!(plan_run(package, &inputs).is_err(), "{package}");
        }
    }

    #[test]
    fn plan_run_non_multiverse_installable() {
        let inputs = BTreeMap::from([("nixpkgs".to_string(), "github:NixOS/nixpkgs".to_string())]);
        let p = plan_run("nixpkgs.hello", &inputs).unwrap();
        assert_eq!(p.mvs_spec, None);
        assert_eq!(p.nix, NixTarget::Installable("github:NixOS/nixpkgs#hello".into()));
        assert_eq!(plan_run("hello", &BTreeMap::new()).unwrap().nix, NixTarget::Installable("nixpkgs#hello".into()));
        assert!(plan_run("zz.hello", &BTreeMap::new()).is_err());
    }
}
