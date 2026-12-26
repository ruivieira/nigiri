//! `nigiri.skills`: pure skill catalog rendering and retrieval backed by
//! `skill-engine`.
//!
//! No filesystem or network access. Discovery, frontmatter parsing and
//! loading stay in the Lua skill plugin; these functions only convert records
//! and run the routing presets.

use std::str::FromStr;

use mlua::{Lua, Result as LuaResult, Table};
use nigiri_lua_macro::{lua_fn, lua_table};
use serde::Serialize;
use skill_engine::traits::SkillRetriever;
use skill_engine::{
    Catalog, ContentHash, LexicalConfig, MatchField, PRESET_NAMES, Preset, RenderedCatalog,
    RetrieveRequest, SkillHit, SkillRecord, SkillScope, SkillTrust, StaticDiscovery, TrustFilter,
    catalog, lexical, on_demand,
};
use tokio::task::{spawn_blocking, yield_now};

use crate::api::util::convert::{TableExt, reject_unknown_fields};

const CONTEXT: &str = "nigiri.skills";
const RECORD_FIELDS: [&str; 9] = [
    "name",
    "description",
    "body",
    "tags",
    "requires",
    "scope",
    "location",
    "trust",
    "content_hash",
];
const RENDER_OPTS: [&str; 2] = ["preset", "budget_chars"];
const SEARCH_OPTS: [&str; 3] = ["preset", "limit", "include_untrusted"];

#[derive(Serialize)]
struct RecordSource<'a> {
    name: &'a str,
    description: &'a str,
    body: Option<&'a str>,
    tags: &'a [String],
    requires: &'a [String],
    scope: SkillScope,
    location: &'a str,
    trust: SkillTrust,
}

fn runtime_error(error: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(error.to_string())
}

fn string_list(table: Option<Table>) -> LuaResult<Vec<String>> {
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    table.sequence_values::<String>().collect()
}

fn parse_scope(value: Option<String>) -> LuaResult<SkillScope> {
    match value {
        None => Ok(SkillScope::User),
        Some(text) => SkillScope::from_str(&text).map_err(runtime_error),
    }
}

fn parse_trust(value: Option<String>) -> LuaResult<SkillTrust> {
    match value {
        None => Ok(SkillTrust::Trusted),
        Some(text) => SkillTrust::from_str(&text).map_err(runtime_error),
    }
}

fn parse_preset(opts: Option<&Table>) -> LuaResult<Preset> {
    match opts.opt::<String>("preset")? {
        None => Ok(Preset::default()),
        Some(text) => Preset::from_str(&text).map_err(runtime_error),
    }
}

fn derive_content_hash(record: &SkillRecord) -> LuaResult<ContentHash> {
    let source = RecordSource {
        name: &record.name,
        description: &record.description,
        body: record.body.as_deref(),
        tags: &record.tags,
        requires: &record.requires,
        scope: record.scope,
        location: &record.location,
        trust: record.trust,
    };
    let bytes = serde_json::to_vec(&source).map_err(runtime_error)?;
    Ok(ContentHash::of(bytes))
}

fn parse_record(table: Table) -> LuaResult<SkillRecord> {
    reject_unknown_fields(&table, &RECORD_FIELDS, CONTEXT)?;
    let name: String = table
        .opt::<String>("name")?
        .ok_or_else(|| mlua::Error::runtime(format!("{CONTEXT}: record 'name' is required")))?;
    let description = table.opt::<String>("description")?.unwrap_or_default();
    let body = table.opt::<String>("body")?;
    let tags = string_list(table.opt::<Table>("tags")?)?;
    let requires = string_list(table.opt::<Table>("requires")?)?;
    let scope = parse_scope(table.opt::<String>("scope")?)?;
    let trust = parse_trust(table.opt::<String>("trust")?)?;
    let location = table.opt::<String>("location")?.unwrap_or_default();
    let content_hash_text = table.opt::<String>("content_hash")?;
    let supplied_hash = content_hash_text.is_some();
    let content_hash = match content_hash_text {
        Some(hex) => ContentHash::from_str(&hex).map_err(runtime_error)?,
        None => ContentHash::default(),
    };
    let mut record = SkillRecord::new(name, description, content_hash)
        .tags(tags)
        .requires(requires)
        .scope(scope)
        .location(location)
        .trust(trust);
    if let Some(body) = body {
        record = record.body(body);
    }
    if !supplied_hash {
        record.content_hash = derive_content_hash(&record)?;
    }
    Ok(record)
}

async fn parse_records(records: Table) -> LuaResult<Vec<SkillRecord>> {
    let mut parsed = Vec::new();
    let mut position = 1;
    loop {
        let prefix = || format!("{CONTEXT}: records[{position}]:");
        let entry: Option<Table> = records
            .raw_get(position)
            .map_err(|error| mlua::Error::runtime(format!("{} {error}", prefix())))?;
        let Some(entry) = entry else {
            break;
        };
        let record = parse_record(entry)
            .map_err(|error| mlua::Error::runtime(format!("{} {error}", prefix())))?;
        parsed.push(record);
        position += 1;
        yield_now().await;
    }
    Ok(parsed)
}

fn render_with(
    records: Vec<SkillRecord>,
    preset: Preset,
    budget_chars: Option<usize>,
) -> skill_engine::Result<RenderedCatalog> {
    match preset {
        Preset::Catalog => {
            let engine = catalog(StaticDiscovery::new(records));
            let catalog = engine.refresh()?;
            engine.render(&catalog, budget_chars)
        }
        Preset::OnDemand => {
            let engine = on_demand(StaticDiscovery::new(records));
            let catalog = engine.refresh()?;
            engine.render(&catalog, budget_chars)
        }
        Preset::Lexical => {
            let engine = lexical(StaticDiscovery::new(records), LexicalConfig::default());
            let catalog = engine.refresh()?;
            engine.render(&catalog, budget_chars)
        }
    }
}

fn search_with(
    records: Vec<SkillRecord>,
    preset: Preset,
    request: &RetrieveRequest,
) -> skill_engine::Result<Vec<SkillHit>> {
    let catalog = Catalog::from_records(records)?;
    let records = catalog.records();
    match preset {
        Preset::Catalog => skill_engine::NoRetrieval.retrieve(&records, request),
        Preset::OnDemand | Preset::Lexical => {
            skill_engine::LexicalRetriever::new(LexicalConfig::default())
                .retrieve(&records, request)
        }
    }
}

fn match_field_name(field: MatchField) -> &'static str {
    match field {
        MatchField::Name => "name",
        MatchField::Description => "description",
        MatchField::Tags => "tags",
        MatchField::Body => "body",
        MatchField::Trigram => "trigram",
    }
}

/// Render skill records as an `<available_skills>` catalog block. Pure: no
/// filesystem or network access.
///
/// Records are `{ name, description, body?, tags?, requires?, scope?,
/// location?, trust?, content_hash? }`. A missing `content_hash` is derived
/// deterministically from the supplied fields and body. Unknown presets,
/// scopes and trust values throw an error.
///
/// The preset changes the prefix bytes: `catalog` reproduces the current
/// `<available_skills>` text exactly, `on_demand` lists names with a search
/// guidance line, and `lexical` lists clipped descriptions under a character
/// budget. `budget_chars` is a hard character ceiling: rendering throws an
/// error when the required block cannot fit inside it.
///
/// @param records table Array of skill record tables.
/// @param opts table? `{ preset = "catalog"|"on_demand"|"lexical", budget_chars = integer }`.
/// @return (string) Rendered catalog text.
/// @example
/// local text = nigiri.skills.render(records, { preset = "on_demand" })
/// local compact = nigiri.skills.render(records, { preset = "lexical", budget_chars = 400 })
#[lua_fn]
async fn render(_lua: Lua, records: Table, opts: Option<Table>) -> LuaResult<String> {
    if let Some(opts) = &opts {
        reject_unknown_fields(opts, &RENDER_OPTS, "nigiri.skills.render")?;
    }
    let preset = parse_preset(opts.as_ref())?;
    let budget_chars = opts.as_ref().opt::<usize>("budget_chars")?;
    let parsed = parse_records(records).await?;
    let rendered = spawn_blocking(move || render_with(parsed, preset, budget_chars))
        .await
        .map_err(|error| runtime_error(error.to_string()))?
        .map_err(runtime_error)?;
    if let Some(budget) = budget_chars
        && rendered.chars > budget
    {
        return Err(runtime_error(format!(
            "{CONTEXT}: budget_chars {budget} requires at least {} characters",
            rendered.chars
        )));
    }
    Ok(rendered.text)
}

/// Search skill records for a query. Pure: no filesystem or network access.
///
/// `on_demand` and `lexical` use lexical BM25F ranking with a character
/// trigram fallback for identifier and path queries. `catalog` performs no
/// retrieval and returns an empty array. Untrusted records are included by
/// default to match the visible catalog. Pass `include_untrusted = false` to
/// keep only trusted records.
///
/// @param records table Array of skill record tables.
/// @param query string Search query.
/// @param opts table? `{ preset = "catalog"|"on_demand"|"lexical", limit = integer, include_untrusted = boolean }`.
/// @return (table) Array of `{ name, score, matched_fields }`, best first.
/// @example
/// local hits = nigiri.skills.search(records, "cut a release", { preset = "lexical", limit = 5 })
/// for _, hit in ipairs(hits) do print(hit.name, hit.score) end
#[lua_fn]
async fn search(lua: Lua, records: Table, query: String, opts: Option<Table>) -> LuaResult<Table> {
    if let Some(opts) = &opts {
        reject_unknown_fields(opts, &SEARCH_OPTS, "nigiri.skills.search")?;
    }
    let preset = parse_preset(opts.as_ref())?;
    let limit = opts.as_ref().opt::<usize>("limit")?;
    let include_untrusted = opts.as_ref().opt_bool("include_untrusted").unwrap_or(true);
    let mut request = RetrieveRequest::new(query);
    if let Some(limit) = limit {
        request = request.limit(limit);
    }
    request = request.trust(if include_untrusted {
        TrustFilter::All
    } else {
        TrustFilter::TrustedOnly
    });
    let parsed = parse_records(records).await?;
    let hits = spawn_blocking(move || search_with(parsed, preset, &request))
        .await
        .map_err(|error| runtime_error(error.to_string()))?
        .map_err(runtime_error)?;
    let out = lua.create_table_with_capacity(hits.len(), 0)?;
    for hit in hits {
        let entry = lua.create_table_with_capacity(0, 3)?;
        entry.set("name", hit.name)?;
        entry.set("score", hit.score)?;
        let fields = lua.create_table_with_capacity(hit.matched_fields.len(), 0)?;
        for field in hit.matched_fields {
            fields.push(match_field_name(field))?;
        }
        entry.set("matched_fields", fields)?;
        out.push(entry)?;
    }
    Ok(out)
}

/// Return the built-in preset names in stable order.
///
/// @return (table) Array of strings: `catalog`, `on_demand`, `lexical`.
/// @example
/// local names = nigiri.skills.presets()
#[lua_fn]
fn presets(lua: &Lua) -> LuaResult<Table> {
    let out = lua.create_table_with_capacity(PRESET_NAMES.len(), 0)?;
    for name in PRESET_NAMES {
        out.push(name)?;
    }
    Ok(out)
}

lua_table! {
    /// Pure skill catalog rendering and retrieval, backed by `skill-engine`.
    ///
    /// Discovery, frontmatter parsing and loading stay in the Lua skill
    /// plugin. These functions only convert record tables and run the routing
    /// presets, with no filesystem or network access.
    ///
    /// ```lua
    /// local text = nigiri.skills.render(records, { preset = "catalog" })
    /// local hits = nigiri.skills.search(records, "release", { preset = "lexical", limit = 5 })
    /// ```
    "nigiri.skills" => pub(crate) fn create_skills_table(), DOCS [
        render, search, presets,
    ]
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use crate::api::util::convert::UNKNOWN_FIELD_ERR;

    use super::*;

    const UNKNOWN_PRESET_ERR: &str = "unknown skill preset";
    const UNKNOWN_SCOPE_ERR: &str = "unknown skill scope";
    const UNKNOWN_TRUST_ERR: &str = "unknown skill trust";
    const INVALID_CONTENT_HASH_ERR: &str = "content hash";
    const SUPPLIED_CONTENT_HASH: &str =
        "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    const BODY_FIRST: &str = "first body";
    const BODY_CHANGED: &str = "changed body";

    fn lua() -> Lua {
        let lua = Lua::new();
        let table = create_skills_table(&lua).unwrap();
        lua.globals().set("skills", table).unwrap();
        lua
    }

    fn record_table(lua: &Lua, body: &str) -> Table {
        let table = lua.create_table().unwrap();
        table.set("name", "a").unwrap();
        table.set("description", "d").unwrap();
        table.set("body", body).unwrap();
        table
    }

    #[tokio::test]
    async fn presets_lists_all_built_in_names() {
        let lua = lua();
        let presets: Vec<String> = lua
            .load("return skills.presets()")
            .eval_async()
            .await
            .unwrap();
        assert_eq!(presets, PRESET_NAMES);
    }

    #[tokio::test]
    async fn render_catalog_matches_lua_bytes() {
        let lua = lua();
        let text: String = lua
            .load(
                r#"
                return skills.render({
                    { name = "zeta", description = "Z skill" },
                    { name = "alpha", description = "A skill", tags = { "git" } },
                })
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(
            text,
            "\n\n<available_skills>\n- alpha: A skill\n- zeta: Z skill\n</available_skills>"
        );
    }

    #[tokio::test]
    async fn render_on_demand_hides_descriptions() {
        let lua = lua();
        let on_demand: String = lua
            .load(r#"return skills.render({ { name = "alpha", description = "hidden", tags = { "git" } } }, { preset = "on_demand" })"#)
            .eval_async()
            .await
            .unwrap();
        assert!(on_demand.contains("- alpha [git]"));
        assert!(!on_demand.contains("hidden"));
    }

    #[tokio::test]
    async fn render_lexical_includes_clipped_descriptions() {
        let lua = lua();
        let lexical: String = lua
            .load(r#"return skills.render({ { name = "alpha", description = "A skill" } }, { preset = "lexical", budget_chars = 400 })"#)
            .eval_async()
            .await
            .unwrap();
        assert!(lexical.contains("- alpha: A skill"));
    }

    #[tokio::test]
    async fn search_respects_limit() {
        let lua = lua();
        let names: Vec<String> = lua
            .load(
                r#"
                local hits = skills.search({
                    { name = "release", description = "Cut a tagged release", tags = { "git" } },
                    { name = "project", description = "Project release notes", scope = "project", trust = "untrusted" },
                }, "release", { preset = "lexical", limit = 1 })
                local out = {}
                for _, hit in ipairs(hits) do out[#out + 1] = hit.name end
                return out
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(names, vec!["release"]);
    }

    #[tokio::test]
    async fn search_trusted_only_filters_untrusted() {
        let lua = lua();
        let trusted_only: usize = lua
            .load(
                r#"
                local hits = skills.search({
                    { name = "release", description = "Cut a tagged release" },
                    { name = "project", description = "Project release", trust = "untrusted" },
                }, "release", { preset = "on_demand", include_untrusted = false })
                for _, hit in ipairs(hits) do
                    assert(hit.name ~= "project")
                end
                return #hits
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert!(trusted_only >= 1);
    }

    const BUDGET_REQUIRED_ERR: &str = "requires at least";

    #[test_case(r#"return skills.render({}, { preset = "lexical", budget_chars = 0 })"# ; "empty_catalog")]
    #[test_case(r#"return skills.render({ { name = "a", description = "A skill" } }, { preset = "lexical", budget_chars = 0 })"# ; "nonempty_catalog")]
    #[tokio::test]
    async fn lexical_budget_zero_is_rejected(source: &str) {
        let lua = lua();
        let error = lua
            .load(source)
            .eval_async::<String>()
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("budget_chars 0"), "{error}");
        assert!(error.contains(BUDGET_REQUIRED_ERR), "{error}");
    }

    #[tokio::test]
    async fn lexical_budget_400_stays_within_ceiling() {
        let lua = lua();
        let text: String = lua
            .load(
                r#"return skills.render({ { name = "alpha", description = "A skill" } }, { preset = "lexical", budget_chars = 400 })"#,
            )
            .eval_async()
            .await
            .unwrap();
        assert!(
            text.chars().count() <= 400,
            "{} chars",
            text.chars().count()
        );
    }

    #[tokio::test]
    async fn search_catalog_preset_returns_empty() {
        let lua = lua();
        let count: usize = lua
            .load(r#"return #skills.search({ { name = "a", description = "a" } }, "a")"#)
            .eval_async()
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test_case(r#"skills.render({}, { preset = "graph" })"#, UNKNOWN_PRESET_ERR ; "unknown_preset")]
    #[test_case(r#"skills.render({ { name = "a", scope = "other" } })"#, UNKNOWN_SCOPE_ERR ; "unknown_scope")]
    #[test_case(r#"skills.render({ { name = "a", trust = "other" } })"#, UNKNOWN_TRUST_ERR ; "unknown_trust")]
    #[test_case(r#"skills.render({ { name = "a", content_hash = "abc" } })"#, INVALID_CONTENT_HASH_ERR ; "invalid_content_hash")]
    #[test_case(r#"skills.render({ { name = "a", extra = true } })"#, UNKNOWN_FIELD_ERR ; "render_unknown_field")]
    #[test_case(r#"skills.search({}, "", { extra = true })"#, UNKNOWN_FIELD_ERR ; "search_unknown_field")]
    #[tokio::test]
    async fn invalid_record_inputs_throw(source: &str, expected: &str) {
        let lua = lua();
        let error = lua.load(source).exec_async().await.unwrap_err().to_string();
        assert!(error.contains(expected), "{source}: {error}");
    }

    #[tokio::test]
    async fn invalid_record_at_position_two_reports_one_based_index() {
        let lua = lua();
        let error = lua
            .load(r#"return skills.render({ { name = "a" }, { name = "b", extra = true } })"#)
            .eval_async::<String>()
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("nigiri.skills: records[2]:"),
            "expected one-based records[2] prefix: {error}"
        );
    }

    #[tokio::test]
    async fn non_table_entry_at_position_two_reports_one_based_index() {
        let lua = lua();
        let error = lua
            .load(r#"return skills.render({ { name = "a" }, 42 })"#)
            .eval_async::<String>()
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("nigiri.skills: records[2]:"),
            "expected one-based records[2] prefix: {error}"
        );
    }

    #[tokio::test]
    async fn content_hash_is_derived_deterministically_and_round_trips() {
        let lua = lua();
        let first = parse_record(record_table(&lua, BODY_FIRST)).unwrap();
        let same = parse_record(record_table(&lua, BODY_FIRST)).unwrap();
        assert_eq!(first.content_hash, same.content_hash);
        assert_ne!(first.content_hash, ContentHash::default());

        let changed = parse_record(record_table(&lua, BODY_CHANGED)).unwrap();
        assert_ne!(first.content_hash, changed.content_hash);

        let supplied = record_table(&lua, BODY_FIRST);
        supplied.set("content_hash", SUPPLIED_CONTENT_HASH).unwrap();
        let parsed = parse_record(supplied).unwrap();
        assert_eq!(parsed.content_hash.to_string(), SUPPLIED_CONTENT_HASH);
    }
}
