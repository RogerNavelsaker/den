//! Parsing and rendering for `den pkg search`. Every hit is a copy-pasteable `<alias>.<pkg>` ref.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::nix::{is_multiverse_input, valid_pkg_idents, PkgRef};

/// Alias of the first multiverse `[inputs]` entry, defaulting to `nx`.
pub fn multiverse_alias(inputs: &BTreeMap<String, String>) -> String {
    inputs
        .iter()
        .find(|(alias, url)| is_multiverse_input(alias, url))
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

#[derive(Debug, PartialEq)]
pub enum NixTarget {
    /// `<url>#<attr>` flake installable.
    Installable(String),
    /// Nix expression for `nix run --impure --expr`.
    Expr(String),
}

#[derive(Debug, PartialEq)]
pub struct RunPlan {
    /// `mvs run` spec; `None` when mvs cannot express the request (`^outputs`, `daysBehind`, non-multiverse).
    pub mvs_spec: Option<String>,
    pub nix: NixTarget,
}

/// Plans `den pkg run <[alias.]name[@rev][^out1,out2]>`; `inputs` URLs are already lock-resolved.
/// Run executes one derivation, so an expression uses the first listed output; an installable passes the full `^a,b` list to nix.
pub fn plan_run(package: &str, inputs: &BTreeMap<String, String>) -> Result<RunPlan, String> {
    crate::nix::check_spec(package)?;
    let pkg = PkgRef::parse(package);
    let PkgRef { base: pkg_ref, rev, output } = pkg;
    if pkg.all_outputs() {
        return Err(format!("'^*' in '{package}' cannot be run: run executes one output; name it (e.g. '^bin') or omit '^' for the default"));
    }
    let outputs = pkg.outputs();
    let first_output = outputs.first().copied();
    if pkg_ref.starts_with("pkgs.") { return Err("pkgs.* package references are unsupported; use a configured input or an unqualified name".into()); }
    let qualified = pkg.split_input().filter(|(a, _)| inputs.contains_key(*a));
    let mv_alias = inputs.iter().any(|(a, u)| is_multiverse_input(a, u)).then(|| multiverse_alias(inputs));
    let (alias, name) = match (qualified, &mv_alias) {
        (Some((a, n)), _) => (Some(a.to_string()), n),
        (None, Some(a)) => (Some(a.clone()), pkg_ref),
        (None, None) if !pkg_ref.contains('.') => (None, pkg_ref),
        (None, None) => {
            let a = pkg_ref.split(['.', ':']).next().unwrap_or(pkg_ref);
            return Err(format!("unknown input '{a}' in '{package}'; see 'den input list'"));
        }
    };
    if !valid_pkg_idents(alias.as_deref(), name, &outputs) {
        return Err(format!("invalid package identifier in '{package}'"));
    }
    if rev.is_some() && alias.as_ref().is_none_or(|a| !is_multiverse_input(a, &inputs[a])) {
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
    if !is_multiverse_input(&alias, url) {
        let expr = crate::nix::non_multiverse_pkg_expr(&crate::nix::nix_str_escape(url), name, first_output);
        return Ok(RunPlan { mvs_spec: None, nix: NixTarget::Expr(expr) });
    }
    let is_days = rev.is_some_and(|r| r.starts_with("daysBehind:"));
    let mvs_spec = (outputs.is_empty() && !is_days).then(|| match rev {
        Some(r) => format!("{name}@{r}"),
        None => name.to_string(),
    });
    // Run needs one derivation: the first named output, or the default derivation (eval path, never the fast index).
    let expr = match outputs.first() {
        Some(_) => crate::nix::pkg_expr(package, "m", name, rev, &outputs[..1], true)?.remove(0),
        None => crate::nix::pkg_drv_expr(package, "m", name, rev, true, false)?,
    };
    let nix = NixTarget::Expr(format!(
        "let m = (builtins.getFlake {}).multiverse.${{builtins.currentSystem}}; in {expr}",
        crate::nix::nix_str_escape(url)
    ));
    Ok(RunPlan { mvs_spec, nix })
}

/// Nix lambda for `den pkg show`: `default_outputs` mirrors the install expression (`meta.outputsToInstall`, else `[ "out" ]`).
pub const PKG_SHOW_INNER: &str = "p: { version = p.version or \"\"; outputs = p.outputs or [ \"out\" ]; default_outputs = (p.meta or {}).outputsToInstall or [ \"out\" ]; meta = p.meta or {}; }";

#[derive(Debug, PartialEq)]
pub struct PkgInfo {
    pub version: String,
    pub outputs: Vec<String>,
    /// Outputs installed when the spec has no `^` (`meta.outputsToInstall`).
    pub default_outputs: Vec<String>,
    pub description: String,
    pub homepage: Vec<String>,
}

/// Renders `outputs` with `*` on each default, e.g. `out, bin*, man*, dev`.
pub fn outputs_with_default_marks(info: &PkgInfo) -> String {
    info.outputs
        .iter()
        .map(|o| if info.default_outputs.contains(o) { format!("{o}*") } else { o.clone() })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parses `{ version, outputs, default_outputs, meta: { description, homepage } }`; `homepage` may be a string or an array.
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
        default_outputs: strings(v.get("default_outputs")),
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
        Some("legacyPackages" | "packages" | "nixpkgs") => {
            parts.next();
            parts.collect::<Vec<_>>().join(".")
        }
        _ => path.to_string(),
    }
}

/// Evaluates `builtins.attrNames (f.nixpkgs.${s} or {})`-style JSON output into hits matching `q`.
pub fn parse_attr_names_hits(raw: &str, alias: &str, q: &str) -> Result<Vec<Hit>, String> {
    let names: Vec<String> = serde_json::from_str(raw).map_err(|e| format!("unparseable attr names: {e}"))?;
    let q = q.to_lowercase();
    Ok(names
        .into_iter()
        .filter(|n| n.to_lowercase().contains(&q))
        .map(|attr| Hit { alias: alias.to_string(), attr, version: String::new(), extra_key: "description", extra: String::new() })
        .collect())
}

/// Nix expression listing package names under `f.nixpkgs.${s}`.
pub fn nixpkgs_attr_names_expr(escaped_url: &str) -> String {
    format!("let f = builtins.getFlake {escaped_url}; s = builtins.currentSystem; in builtins.attrNames (f.nixpkgs.${{s}} or {{}})")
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
    let rows: Vec<Vec<String>> = hits
        .iter()
        .map(|h| vec![h.reference(), h.version.clone(), h.extra.clone()])
        .collect();
    let table = rhizome::ui::table(&["PACKAGE", "VERSION", "STATUS"], &rows);
    if table.is_empty() {
        table
    } else {
        format!("{table}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_rejects_all_outputs_and_plans_default_or_named_output() {
        let inputs = BTreeMap::from([("nx".to_string(), "github:fzakaria/nixpkgs-multiverse".to_string())]);
        let e = plan_run("nx.hello^*", &inputs).err().unwrap();
        assert!(e.contains("cannot be run"), "{e}");
        let named = plan_run("nx.hello^bin", &inputs).unwrap();
        let NixTarget::Expr(expr) = named.nix else { panic!("expected expr") };
        assert!(expr.ends_with("(m.tip.hello.bin)"), "{expr}");
        let default = plan_run("nx.hello", &inputs).unwrap();
        let NixTarget::Expr(expr) = default.nix else { panic!("expected expr") };
        assert!(expr.ends_with("(m.tip.hello)"), "{expr}");
    }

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

    /// Evaluates the real `PKG_SHOW_INNER` lambda on multiverse-, rn-mkFake- and no-meta-shaped attrsets; skipped without `nix`.
    #[test]
    fn pkg_show_inner_reports_default_outputs() {
        if std::process::Command::new("nix").arg("--version").output().is_err() {
            eprintln!("skipping: nix not on PATH");
            return;
        }
        let expr = format!(
            "let f = ({PKG_SHOW_INNER}); in [ \
               (f {{ outputs = [\"out\" \"bin\" \"man\" \"dev\"]; meta = {{ outputsToInstall = [\"out\" \"bin\" \"man\"]; description = \"d\"; }}; version = \"1\"; }}) \
               (f {{ outputs = [\"out\" \"dev\"]; }}) \
             ]"
        );
        let out = std::process::Command::new("nix")
            .args(["eval", "--json", "--impure", "--expr", &expr])
            .output()
            .expect("run nix eval");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v[0]["default_outputs"], serde_json::json!(["out", "bin", "man"]));
        assert_eq!(v[0]["outputs"], serde_json::json!(["out", "bin", "man", "dev"]));
        assert_eq!(v[1]["default_outputs"], serde_json::json!(["out"]));
        let info = parse_pkg_info(&v[0].to_string()).unwrap();
        assert_eq!(outputs_with_default_marks(&info), "out*, bin*, man*, dev");
    }

    #[test]
    fn pkg_info_marks_default_outputs() {
        let info = parse_pkg_info(r#"{"version":"1","outputs":["out","bin","man","dev"],"default_outputs":["out","bin","man"]}"#).unwrap();
        assert_eq!(info.default_outputs, ["out", "bin", "man"]);
        assert_eq!(outputs_with_default_marks(&info), "out*, bin*, man*, dev");
        let none = parse_pkg_info(r#"{"outputs":["out","dev"]}"#).unwrap();
        assert!(none.default_outputs.is_empty());
        assert_eq!(outputs_with_default_marks(&none), "out, dev");
    }

    #[test]
    fn selectors_are_stripped() {
        assert_eq!(PkgRef::parse("nx.hello@abc1234").base, "nx.hello");
        assert_eq!(PkgRef::parse("nx.openssl^dev").base, "nx.openssl");
        assert_eq!(PkgRef::parse("nx.openssl@abc^dev").base, "nx.openssl");
        assert_eq!(PkgRef::parse("nx.hello^dev").base, "nx.hello");
        assert_eq!(PkgRef::parse("hello^dev").base, "hello");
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
        assert_eq!(PkgRef::parse("nx.hello@abc1234^dev").rev, Some("abc1234"));
        assert_eq!(PkgRef::parse("nx.hello^dev").rev, None);
        assert_eq!(PkgRef::parse("nx.hello").rev, None);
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
        assert_eq!(
            render_table(&hits),
            rhizome::ui::table(
                &["PACKAGE", "VERSION", "STATUS"],
                &[
                    vec!["nx.ripgrep".to_string(), "16.0.0".to_string(), "current".to_string()],
                    vec!["nx.fd".to_string(), "10".to_string(), "old".to_string()],
                ]
            ) + "\n"
        );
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
        let NixTarget::Expr(e) = p.nix else { panic!("expected Expr") };
        assert!(e.contains("builtins.getFlake \"github:NixOS/nixpkgs\""));
        assert!(e.contains("or (f.nixpkgs.${s}.hello.original or f.nixpkgs.${s}.hello)"));
        let NixTarget::Expr(e) = plan_run("nixpkgs.hello^dev", &inputs).unwrap().nix else { panic!() };
        assert!(e.ends_with("f.nixpkgs.${s}.hello).dev"));
        assert_eq!(plan_run("hello", &BTreeMap::new()).unwrap().nix, NixTarget::Installable("nixpkgs#hello".into()));
        assert!(plan_run("zz.hello", &BTreeMap::new()).is_err());
    }

    #[test]
    fn nixpkgs_attr_fallback_filters_names() {
        assert!(nixpkgs_attr_names_expr("\"u\"").contains("builtins.attrNames (f.nixpkgs.${s} or {})"));
        let hits = parse_attr_names_hits(r#"["gh-ops","ripgrep","GH-x"]"#, "rn", "gh").unwrap();
        assert_eq!(hits.iter().map(Hit::reference).collect::<Vec<_>>(), ["rn.gh-ops", "rn.GH-x"]);
        assert_eq!(nix_attr("x#nixpkgs.x86_64-linux.gh-ops"), "gh-ops");
    }
}

#[cfg(test)]
mod multi_output_run_tests {
    use super::*;

    #[test]
    fn run_multi_output_pins_once_and_execs_first_output() {
        let inputs = BTreeMap::from([("nx".to_string(), "github:x/multiverse".to_string())]);
        let p = plan_run("nx.hello@abc^dev,pi", &inputs).unwrap();
        assert_eq!(p.mvs_spec, None);
        let NixTarget::Expr(x) = p.nix else { panic!() };
        assert!(x.contains("m.at \"abc\"") && x.contains("hello.dev") && !x.contains("hello.pi"), "{x}");
        let NixTarget::Expr(e) = plan_run("nixpkgs.hello^dev,pi", &BTreeMap::from([("nixpkgs".to_string(), "github:NixOS/nixpkgs".to_string())])).unwrap().nix else { panic!() };
        assert!(e.ends_with("f.nixpkgs.${s}.hello).dev"), "{e}");
        assert_eq!(plan_run("hello^dev,pi", &BTreeMap::new()).unwrap().nix, NixTarget::Installable("nixpkgs#hello^dev,pi".into()));
        assert!(plan_run("nx.hello^dev,", &inputs).is_err());
    }
}
