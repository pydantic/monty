use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    sync::LazyLock,
};

use regex::Regex;

use super::{
    BodyKind, Mir, StatementKind,
    flow::local_mentions,
    places::ReceiverEffects,
    scan::IMMEDIATE,
    syntax::{copied_local, fields, split_top_level},
    types::{generic, option_arg, regex, result_args, same_spelling, signature},
};

static ENUM_DECLARATION: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?m)^([ \t]*)(?:pub(?:\([^)]*\))? )?enum ([A-Z]\w*)(?:<[^{}\n]+>)? \{"));
static VARIANT_NAME: LazyLock<Regex> = LazyLock::new(|| regex(r"\A([A-Z]\w*)\s*"));
static DETACHED_FIELDS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:bool|[ui](?:8|16|32|64|size)|String|StringId|InlineStr|Vec<CallId>)\z"));
static PRIMITIVE_FIELD: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:\(\)|bool|char|f32|f64|[ui](?:8|16|32|64|128|size))\z"));
static VALUE_CONSTRUCTION: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:value::)?Value::(\w+)(?:\(.+\))?\z"));
pub(super) static OPTION_NONE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:const )?(?:std::option::)?Option::<.+>::None\z"));
static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| regex(r"\A[\p{XID_Start}_]\p{XID_Continue}*\z"));

pub(super) type Products = HashMap<&'static str, Vec<(&'static str, usize, &'static str)>>;

#[derive(Default)]
pub(super) struct RuntimeTags<'a> {
    pub(super) value_ref: Option<u32>,
    pub(super) immediate_results: HashSet<&'a str>,
    pub(super) borrowed_clones: HashSet<&'a str>,
    pub(super) rejects_ref: HashSet<String>,
    pub(super) unit_enums: HashMap<String, EnumLayout>,
    pub(super) heap_id_newtypes: HashSet<&'a str>,
    pub(super) receiver_effects: HashMap<&'a str, ReceiverEffects>,
    pub(super) immediate_successes: HashSet<&'a str>,
    pub(super) products: Products,
    pub(super) empty_execution_constructor: bool,
    pub(super) raw_handoffs: bool,
    pub(super) inline_generators: HashSet<&'a str>,
}

impl<'a> RuntimeTags<'a> {
    pub(super) fn collect(mir: &Mir<'a>, value_ref: Option<u32>, rejects_ref: HashSet<String>) -> Self {
        let root = Path::new("crates/monty/src");
        let mut tags = Self {
            value_ref,
            rejects_ref,
            unit_enums: unit_enum_tags(root),
            heap_id_newtypes: heap_id_newtypes(mir),
            products: verified_products(root),
            raw_handoffs: declaration_matches(
                root,
                "heap/mod.rs",
                "pub struct HeapAllocation<'a, T> { id: HeapId, ptr: HeapPtr<'a>, read: Option<HeapObjectRead<'a, T>>, }",
            ) && declaration_matches(root, "heap/mod.rs", "pub fn id(&self) -> HeapId { self.id }"),
            ..Self::default()
        };
        tags.immediate_results = immediate_value_results(mir, &tags);
        tags
    }

    pub(super) fn variant_fields(&self, ty: &str) -> Option<Vec<(&str, usize)>> {
        let name = generic(ty).map_or(ty, |(name, _)| name);
        if let Some(layout) = self.unit_enums.get(name) {
            Some(
                layout
                    .payloads
                    .iter()
                    .map(|(variant, fields)| (variant.as_str(), *fields))
                    .collect(),
            )
        } else if option_arg(ty).is_some() && (ty.starts_with("std::option::") || !self.unit_enums.is_empty()) {
            Some(vec![("None", 0), ("Some", 1)])
        } else if result_args(ty).is_some() && (ty.starts_with("std::result::") || !self.unit_enums.is_empty()) {
            Some(vec![("Ok", 1), ("Err", 1)])
        } else {
            None
        }
    }

    /// The only variant that can carry a cleanup obligation, when known.
    pub(super) fn owning_tag(&self, ty: &str) -> Option<u32> {
        if option_arg(ty).is_some() {
            Some(1)
        } else if matches!(ty, "Value" | "value::Value") {
            self.value_ref
        } else {
            let (tag, _) = self.unit_enums.get(ty)?.sole_heap_field?;
            u32::try_from(tag).ok()
        }
    }

    /// Check that a projected ID accounts for the entire obligation of a tracked carrier.
    pub(super) fn is_sole_heap_field(&self, ty: &str, root: &str, field: &str) -> bool {
        if self.heap_id_newtypes.contains(ty) {
            return field == format!("({root}.0: heap::HeapId)");
        }
        self.unit_enums.get(ty).is_some_and(|layout| {
            layout.sole_heap_field.is_some_and(|(tag, slot)| {
                let (variant, _) = &layout.payloads[tag];
                field == format!("(({root} as {variant}).{slot}: heap::HeapId)")
            })
        })
    }

    pub(super) fn immediate_value(&self, rhs: &str) -> bool {
        IMMEDIATE.is_match(rhs)
            || (self.value_ref.is_some()
                && VALUE_CONSTRUCTION
                    .captures(rhs.strip_prefix("const ").unwrap_or(rhs))
                    .is_some_and(|variant| &variant[1] != "Ref"))
    }

    pub(super) fn unit_variant_tag<'t>(&'t self, ty: &str, rhs: &str) -> Option<&'t str> {
        let constructor = rhs
            .strip_prefix("const ")
            .unwrap_or(rhs)
            .split('(')
            .next()?
            .split(" {")
            .next()?;
        let (prefix, variant) = constructor.rsplit_once("::")?;
        same_spelling(prefix, ty).then_some(())?;
        self.unit_enums.get(ty)?.units.get(variant).map(String::as_str)
    }
}

#[derive(Clone)]
pub(super) struct EnumLayout {
    pub(super) units: HashMap<String, String>,
    pub(super) payloads: Vec<(String, usize)>,
    /// A raw ID can account for a whole enum's cleanup only if all other fields are primitive.
    sole_heap_field: Option<(usize, usize)>,
}

/// A compiler-emitted tuple constructor witnesses the entire layout of a raw ID newtype.
fn heap_id_newtypes<'a>(mir: &Mir<'a>) -> HashSet<&'a str> {
    let mut result = HashSet::new();
    let mut seen = HashSet::new();
    let mut ambiguous = HashSet::new();
    for body in &mir.bodies {
        let BodyKind::Function { name, ctfe: false } = body.kind else {
            continue;
        };
        let Some((parameters, ty)) = signature(body).filter(|(_, ty)| *ty == name) else {
            continue;
        };
        if !seen.insert(ty) {
            ambiguous.insert(ty);
        }
        if !matches!(parameters, "_1: HeapId" | "_1: heap::HeapId") {
            continue;
        }
        let [block] = &mir.blocks[body.blocks.clone()] else {
            continue;
        };
        let [assign, ret] = mir.rows(block) else {
            continue;
        };
        if let StatementKind::Assign { place: "_0", value } = assign.kind
            && let Some(argument) = value
                .strip_prefix(name)
                .and_then(|v| v.strip_prefix('('))
                .and_then(|v| v.strip_suffix(')'))
            && copied_local(argument) == Some("_1")
            && ret.text == "return;"
            && let Some(output) = mir.locals[body.locals.clone()].iter().find(|local| local.name == "_0")
            && same_spelling(ty, output.ty)
        {
            result.extend([ty, output.ty]);
        }
    }
    result.retain(|ty| !ambiguous.contains(ty));
    result
}

fn unit_enum_tags(root: &Path) -> HashMap<String, EnumLayout> {
    fn visit(
        root: &Path,
        dir: &Path,
        candidates: &mut HashMap<String, Vec<(String, Option<EnumLayout>)>>,
        detached: &HashMap<&str, &str>,
    ) {
        let Ok(paths) = fs::read_dir(dir) else {
            return;
        };
        for entry in paths.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|ty| ty.is_dir()) {
                visit(root, &path, candidates, detached);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && let Ok(source) = fs::read_to_string(&path)
            {
                let relative = path.strip_prefix(root).expect("descendant").with_extension("");
                let mut module: Vec<_> = relative.iter().filter_map(|part| part.to_str()).collect();
                if matches!(module.last(), Some(&("mod" | "lib"))) {
                    module.pop();
                }
                for declaration in ENUM_DECLARATION.captures_iter(&source) {
                    let indent = &declaration[1];
                    let name = &declaration[2];
                    let mut parts = module.clone();
                    parts.push(name);
                    let qualified = parts.join("::");
                    let start = declaration.get(0).expect("whole match").end();
                    let close = format!("\n{indent}}}");
                    let layout = source[start..]
                        .split_once(&close)
                        .and_then(|(body, _)| unit_variants(body, detached.get(qualified.as_str()).copied()));
                    candidates.entry(name.to_owned()).or_default().push((qualified, layout));
                }
            }
        }
    }
    let detached = verified_detached_fields(root);
    let mut candidates = HashMap::new();
    visit(root, root, &mut candidates, &detached);
    let mut result = HashMap::new();
    for (name, definitions) in candidates {
        if let [(qualified, Some(layout))] = definitions.as_slice() {
            result.insert(name, layout.clone());
            result.insert(qualified.to_owned(), layout.clone());
            for (offset, _) in qualified.match_indices("::") {
                let suffix = &qualified[offset + 2..];
                if suffix.contains("::") {
                    result.insert(suffix.to_owned(), layout.clone());
                }
            }
        }
    }
    result
}

fn unit_variants(body: &str, detached: Option<&str>) -> Option<EnumLayout> {
    let body = body
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code).trim())
        .filter(|line| !(line.starts_with("#[serde(") && line.ends_with(")]")))
        .collect::<Vec<_>>()
        .join("\n");
    if body.contains('#') {
        return None;
    }
    let mut layout = EnumLayout {
        units: HashMap::new(),
        payloads: Vec::new(),
        sole_heap_field: None,
    };
    let mut other_fields_are_primitive = true;
    for (tag, variant) in fields(&body, ",").filter(|part| !part.is_empty()).enumerate() {
        let name = VARIANT_NAME.captures(variant)?;
        let variant_fields = &variant[name.get(0)?.end()..];
        if variant_fields.is_empty() {
            layout.units.insert(name[1].to_owned(), tag.to_string());
            layout.payloads.push((name[1].to_owned(), 0));
        } else {
            let (contents, closer) = if let Some(contents) = variant_fields.strip_prefix('(') {
                (contents, ")")
            } else {
                (variant_fields.strip_prefix('{')?, "}")
            };
            let (contents, "") = split_top_level(contents, closer)? else {
                return None;
            };
            let mut all_detached = true;
            let mut count = 0;
            for (slot, part) in fields(contents, ",").filter(|part| !part.is_empty()).enumerate() {
                let ty = if closer == "}" {
                    split_top_level(part, ":")?.1
                } else {
                    part
                };
                all_detached &= Some(ty) == detached || DETACHED_FIELDS.is_match(ty);
                if matches!(ty, "HeapId" | "heap::HeapId") && layout.sole_heap_field.is_none() {
                    layout.sole_heap_field = Some((tag, slot));
                } else {
                    other_fields_are_primitive &= PRIMITIVE_FIELD.is_match(ty);
                }
                count += 1;
            }
            if all_detached {
                layout.units.insert(name[1].to_owned(), tag.to_string());
            }
            layout.payloads.push((name[1].to_owned(), count));
        }
    }
    if !other_fields_are_primitive {
        layout.sole_heap_field = None;
    }
    (!layout.payloads.is_empty()).then_some(layout)
}

fn immediate_value_results<'a>(mir: &Mir<'a>, tags: &RuntimeTags<'_>) -> HashSet<&'a str> {
    let mut results = HashMap::new();
    for body in &mir.bodies {
        let BodyKind::Function { name, .. } = body.kind else {
            continue;
        };
        if !matches!(signature(body), Some((_, "value::Value" | "Value"))) || !IDENTIFIER.is_match(name) {
            continue;
        }
        let mut assigned = false;
        let valid = mir.view(body).statements()
            .filter(|statement| local_mentions(statement.text).any(|local| local == "_0")).all(|statement| {
                let direct = matches!(statement.kind, StatementKind::Assign { place: "_0", value } if tags.immediate_value(value));
                assigned |= direct;
                direct
            });
        let valid = valid && assigned;
        results.entry(name).and_modify(|known| *known &= valid).or_insert(valid);
    }
    results
        .into_iter()
        .filter_map(|(name, safe)| safe.then_some(name))
        .collect()
}

fn declaration_matches(root: &Path, relative: &str, text: &str) -> bool {
    fs::read_to_string(root.join(relative)).is_ok_and(|source| {
        let source: Vec<_> = source
            .lines()
            .flat_map(|line| line.split_once("//").map_or(line, |(code, _)| code).split_whitespace())
            .collect();
        let text: Vec<_> = text.split_whitespace().collect();
        source.join(" ").contains(&text.join(" "))
    })
}

fn verified_detached_fields(root: &Path) -> HashMap<&'static str, &'static str> {
    let mut detached = HashMap::new();
    if declaration_matches(
        root,
        "types/re_pattern.rs",
        "pub(crate) struct RePattern { pattern: String, flags: u16, compiled: Regex, compiled_match: OnceCell<Regex>, compiled_fullmatch: OnceCell<Regex>, delegate_size_limit: Option<usize>, }",
    ) {
        detached.insert("modules::re::ResolvedPattern", "Rc<RePattern>");
    }
    if declaration_matches(
        root,
        "types/dir_scan.rs",
        "pub(crate) struct GlobSetup { base: String, parts: Vec<String>, require_dir: bool, last_part: String, case_sensitive: Option<bool>, recurse_symlinks: bool, }",
    ) {
        detached.insert("types::dir_scan::ScanEffect", "GlobSetup");
    }
    detached
}

fn verified_products(root: &Path) -> Products {
    let mut result = HashMap::new();
    if declaration_matches(
        root,
        "bytecode/vm/execution_state.rs",
        "pub(crate) struct ExecutionState { pub(crate) globals: Vec<Value>, pub(crate) cwd: Arc<str>, pub(crate) random: SessionRandom, pub(crate) modules: ModuleCache, }",
    ) {
        for name in ["ExecutionState", "bytecode::vm::execution_state::ExecutionState"] {
            result.insert(
                name,
                vec![
                    ("globals", 0, "std::vec::Vec<value::Value>"),
                    ("modules", 3, "bytecode::vm::module_cache::ModuleCache"),
                ],
            );
        }
    }
    if declaration_matches(root, "types/set.rs", "pub(crate) struct Set(SetStorage);")
        && declaration_matches(
            root,
            "types/set.rs",
            "pub(crate) struct SetStorage { table: PyHashTable<SetEntry>, }",
        )
    {
        result.insert("types::set::Set", vec![("0", 0, "types::set::SetStorage")]);
        result.insert(
            "types::set::SetStorage",
            vec![("table", 0, "types::hash_table::PyHashTable<types::set::SetEntry>")],
        );
    }
    result
}
