//! How expensive a schema supplied by a party of the protocol can make validation.
//!
//! The engine checks every call's arguments against the tool's input schema, results against
//! output schemas, and answers against the schema of an `input` action; the MCP adapter checks
//! structured content against a server's output schema. Deciding validity is cheap (the
//! validator memoizes the subschemas it reaches more than once), but reporting why a value is
//! invalid is not: for `anyOf` and `oneOf`, the validator collects the errors of every branch,
//! so a schema whose branches lead to the same subschema again and again (through `$ref`) makes
//! that report exponential in the number of levels. A schema of a few kilobytes can keep a
//! thread busy for hours that way, with a value the other party returns or arguments a model
//! proposes.
//!
//! [`check_cost`] bounds that work before a schema is used. It walks the schema as the
//! validator does, with local references resolved, and computes for a single path into a value
//! (an adversary picks the deepest and most expensive one, up to the nesting depth a JSON
//! document can have here) how many times a subschema is applied along it:
//!
//! * at one location of the value, a subschema applies itself and, recursively, every subschema
//!   of its in-place keywords (`allOf`, `anyOf`, `oneOf`, `not`, `if`, `then`, `else`,
//!   `dependentSchemas`, `dependencies`, `$ref`, `$dynamicRef`, `$recursiveRef`), counted with
//!   their multiplicity;
//! * one step down, into a member or an item, the subschemas that apply to that member or item
//!   apply there (`properties`, `patternProperties`, `additionalProperties`,
//!   `unevaluatedProperties`, `propertyNames`; `prefixItems`, `items`, `additionalItems`,
//!   `contains`, `unevaluatedItems`), and the path continues with the step that costs most.
//!
//! The count is an upper bound, linear for ordinary recursive schemas (a tree of nodes, any
//! JSON value) and exponential exactly when the same part of a value is checked by more and
//! more copies of a subschema at every level. A schema over [`MAX_SCHEMA_VISITS`], one that
//! refers to itself without descending into the value, or one whose references this check
//! cannot follow (anything but `#`, `#/<pointer>` and `#<anchor>` within the document, or a
//! subschema with an `$id` of its own) does not pass.
//!
//! [`CompiledSchema`](crate::schema::CompiledSchema) runs the check when it compiles a schema,
//! and reports the issues of a value that fails a schema that does not pass it without the
//! branch-by-branch detail. The MCP adapter refuses such schemas outright.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

/// The most times subschemas may be applied along one path into a value.
pub const MAX_SCHEMA_VISITS: u64 = 4096;

/// The deepest path into a value that is considered: arguments and results are parsed with a
/// nesting limit of 128.
const MAX_VALUE_DEPTH: usize = 128;

/// In-place keywords holding one subschema.
const IN_PLACE: &[&str] = &["not", "if", "then", "else", "contentSchema"];
/// In-place keywords holding an array of subschemas.
const IN_PLACE_ARRAYS: &[&str] = &["allOf", "anyOf", "oneOf"];
/// In-place keywords holding an object of subschemas.
const IN_PLACE_MAPS: &[&str] = &["dependentSchemas", "dependencies"];
/// Keywords holding subschemas that are only reached through references.
const DEFINITIONS: &[&str] = &["$defs", "definitions"];

/// One subschema.
#[derive(Default)]
struct Node {
    /// Subschemas applied at the same location (in-place keywords and resolved references).
    same: Vec<usize>,
    /// `properties`.
    properties: Vec<(String, usize)>,
    /// `additionalProperties`: members not in `properties` (nor `patternProperties`).
    additional: Option<usize>,
    /// `patternProperties`, `unevaluatedProperties`, `propertyNames`: any member, counted for
    /// every member (an upper bound).
    any_member: Vec<usize>,
    /// `prefixItems`, or the array form of `items` (before 2020-12).
    prefix: Vec<usize>,
    /// `items` (2020-12), `additionalItems` (before): the items after the prefix.
    rest: Vec<usize>,
    /// `contains`, `unevaluatedItems`: any item.
    any_item: Vec<usize>,
}

/// A step from one location of a value to a member or an item.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Member(String),
    OtherMember,
    Item(usize),
    OtherItem,
}

struct Graph {
    nodes: Vec<Node>,
    /// JSON Pointer (unescaped segments joined by `/`) to node.
    pointers: HashMap<String, usize>,
    anchors: HashMap<String, usize>,
    dynamic_anchors: BTreeMap<String, Vec<usize>>,
    /// References to resolve once every node is known: (node, reference).
    references: Vec<(usize, String, bool)>,
}

/// Why a schema is refused.
type Refusal = String;

/// Check that validating against `schema` stays within [`MAX_SCHEMA_VISITS`] along any path of
/// a value. `Err` says why it does not, as a clause that completes "the schema does not pass
/// because ...".
///
/// ```
/// use reins_protocol::schema::check_cost;
/// use serde_json::json;
///
/// assert!(check_cost(&json!({"type": "object", "properties": {"a": {"type": "string"}}})).is_ok());
/// // 70 branches, each of 70 branches: 4,900 subschemas applied to one value.
/// let wide = json!({
///     "$defs": {"v": {"anyOf": vec![json!({"type": "string"}); 70]}},
///     "anyOf": vec![json!({"$ref": "#/$defs/v"}); 70]
/// });
/// assert!(check_cost(&wide).unwrap_err().contains("more than 4096 times"));
/// ```
pub fn check_cost(schema: &Value) -> Result<(), Refusal> {
    let mut graph = Graph {
        nodes: Vec::new(),
        pointers: HashMap::new(),
        anchors: HashMap::new(),
        dynamic_anchors: BTreeMap::new(),
        references: Vec::new(),
    };
    let root = graph.add(schema, "", true)?;
    graph.resolve(root)?;
    let mut cost = Cost {
        graph: &graph,
        closures: HashMap::new(),
        visiting: BTreeSet::new(),
        paths: HashMap::new(),
    };
    let visits = cost.path(root, MAX_VALUE_DEPTH)?;
    if visits > MAX_SCHEMA_VISITS {
        return Err(too_costly());
    }
    Ok(())
}

fn too_costly() -> Refusal {
    format!(
        "checking a value against it can apply its subschemas more than {MAX_SCHEMA_VISITS} times along one path (branches that lead to the same subschemas again at every level)"
    )
}

impl Graph {
    /// Add the subschema `value` at `pointer` and everything under it; its node.
    fn add(&mut self, value: &Value, pointer: &str, root: bool) -> Result<usize, Refusal> {
        let id = self.nodes.len();
        self.nodes.push(Node::default());
        self.pointers.insert(pointer.to_owned(), id);
        let Value::Object(object) = value else {
            // `true`, `false` or something the validator refused to compile already.
            return Ok(id);
        };
        if !root && object.contains_key("$id") {
            return Err(format!(
                "the subschema at {:?} has an $id of its own, which this check cannot follow",
                display(pointer)
            ));
        }
        if let Some(Value::String(anchor)) = object.get("$anchor") {
            self.anchors.insert(anchor.clone(), id);
        }
        if let Some(Value::String(anchor)) = object.get("$dynamicAnchor") {
            self.anchors.entry(anchor.clone()).or_insert(id);
            self.dynamic_anchors
                .entry(anchor.clone())
                .or_default()
                .push(id);
        }
        for keyword in ["$ref", "$dynamicRef", "$recursiveRef"] {
            if let Some(Value::String(reference)) = object.get(keyword) {
                self.references
                    .push((id, reference.clone(), keyword == "$dynamicRef"));
            }
        }
        for keyword in IN_PLACE {
            if let Some(child) = object.get(*keyword) {
                let child = self.add(child, &join(pointer, keyword), false)?;
                self.nodes[id].same.push(child);
            }
        }
        for keyword in IN_PLACE_ARRAYS {
            if let Some(Value::Array(children)) = object.get(*keyword) {
                for (index, child) in children.iter().enumerate() {
                    let at = join(&join(pointer, keyword), &index.to_string());
                    let child = self.add(child, &at, false)?;
                    self.nodes[id].same.push(child);
                }
            }
        }
        for keyword in IN_PLACE_MAPS {
            for (name, child) in schemas_of(object.get(*keyword)) {
                let child = self.add(child, &join(&join(pointer, keyword), name), false)?;
                self.nodes[id].same.push(child);
            }
        }
        for keyword in DEFINITIONS {
            for (name, child) in schemas_of(object.get(*keyword)) {
                self.add(child, &join(&join(pointer, keyword), name), false)?;
            }
        }
        for (name, child) in schemas_of(object.get("properties")) {
            let child = self.add(child, &join(&join(pointer, "properties"), name), false)?;
            self.nodes[id].properties.push((name.clone(), child));
        }
        for (name, child) in schemas_of(object.get("patternProperties")) {
            let child = self.add(
                child,
                &join(&join(pointer, "patternProperties"), name),
                false,
            )?;
            self.nodes[id].any_member.push(child);
        }
        if let Some(child) = schema_of(object.get("additionalProperties")) {
            let child = self.add(child, &join(pointer, "additionalProperties"), false)?;
            self.nodes[id].additional = Some(child);
        }
        for keyword in ["unevaluatedProperties", "propertyNames"] {
            if let Some(child) = schema_of(object.get(keyword)) {
                let child = self.add(child, &join(pointer, keyword), false)?;
                self.nodes[id].any_member.push(child);
            }
        }
        let mut prefix = Vec::new();
        if let Some(Value::Array(items)) = object.get("prefixItems") {
            prefix.extend(items.iter().enumerate().map(|(index, item)| {
                (
                    join(&join(pointer, "prefixItems"), &index.to_string()),
                    item,
                )
            }));
        }
        match object.get("items") {
            Some(Value::Array(items)) => {
                prefix.extend(items.iter().enumerate().map(|(index, item)| {
                    (join(&join(pointer, "items"), &index.to_string()), item)
                }));
            }
            Some(item) if schema_of(Some(item)).is_some() => {
                let child = self.add(item, &join(pointer, "items"), false)?;
                self.nodes[id].rest.push(child);
            }
            _ => {}
        }
        for (at, item) in prefix {
            if schema_of(Some(item)).is_some() {
                let child = self.add(item, &at, false)?;
                self.nodes[id].prefix.push(child);
            }
        }
        if let Some(child) = schema_of(object.get("additionalItems")) {
            let child = self.add(child, &join(pointer, "additionalItems"), false)?;
            self.nodes[id].rest.push(child);
        }
        for keyword in ["contains", "unevaluatedItems"] {
            if let Some(child) = schema_of(object.get(keyword)) {
                let child = self.add(child, &join(pointer, keyword), false)?;
                self.nodes[id].any_item.push(child);
            }
        }
        Ok(id)
    }

    /// Resolve every reference into an in-place edge.
    fn resolve(&mut self, root: usize) -> Result<(), Refusal> {
        for (node, reference, dynamic) in std::mem::take(&mut self.references) {
            let targets = self.targets(root, &reference, dynamic).ok_or_else(|| {
                format!("its reference {reference:?} cannot be followed by this check (only #, #/<pointer> and #<anchor> within the schema)")
            })?;
            self.nodes[node].same.extend(targets);
        }
        Ok(())
    }

    fn targets(&self, root: usize, reference: &str, dynamic: bool) -> Option<Vec<usize>> {
        let fragment = reference.strip_prefix('#')?;
        if fragment.is_empty() {
            return Some(vec![root]);
        }
        if let Some(pointer) = fragment.strip_prefix('/') {
            let decoded = percent_decode(pointer)?;
            let unescaped: Vec<String> = decoded
                .split('/')
                .map(|segment| segment.replace("~1", "/").replace("~0", "~"))
                .collect();
            let key = unescaped
                .iter()
                .fold(String::new(), |key, segment| join(&key, segment));
            return self.pointers.get(&key).map(|node| vec![*node]);
        }
        if dynamic {
            if let Some(nodes) = self.dynamic_anchors.get(fragment) {
                return Some(nodes.clone());
            }
        }
        self.anchors.get(fragment).map(|node| vec![*node])
    }
}

/// The subschemas of an object of subschemas (`properties`, `$defs`, ...), in name order.
fn schemas_of(value: Option<&Value>) -> Vec<(&String, &Value)> {
    match value {
        Some(Value::Object(members)) => members
            .iter()
            .filter(|(_, child)| schema_of(Some(child)).is_some())
            .collect(),
        _ => Vec::new(),
    }
}

/// `value` when it is a subschema (an object or a boolean).
fn schema_of(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| value.is_object() || value.is_boolean())
}

/// A pointer with one more segment (unescaped; for lookups only).
fn join(pointer: &str, segment: &str) -> String {
    let mut joined = String::with_capacity(pointer.len() + segment.len() + 1);
    joined.push_str(pointer);
    joined.push('\u{0}');
    joined.push_str(segment);
    joined
}

/// A pointer of [`join`] as JSON Pointer text, for messages.
fn display(pointer: &str) -> String {
    pointer
        .split('\u{0}')
        .skip(1)
        .map(|segment| format!("/{}", segment.replace('~', "~0").replace('/', "~1")))
        .collect()
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The visits of a subschema: in place (with multiplicity) and along the costliest path.
struct Cost<'a> {
    graph: &'a Graph,
    /// For each node: every node applied at its location, with multiplicity.
    closures: HashMap<usize, Vec<(usize, u64)>>,
    /// Nodes whose closure is being computed (a reference cycle at one location).
    visiting: BTreeSet<usize>,
    /// (node, depth left) to the visits along the costliest path.
    paths: HashMap<(usize, usize), u64>,
}

impl Cost<'_> {
    /// Every node applied at the location `node` is applied at, with multiplicity: `node` and,
    /// recursively, its in-place subschemas.
    fn closure(&mut self, node: usize) -> Result<Vec<(usize, u64)>, Refusal> {
        if let Some(closure) = self.closures.get(&node) {
            return Ok(closure.clone());
        }
        if !self.visiting.insert(node) {
            return Err(
                "it refers to itself without descending into the value (a $ref cycle at one location)"
                    .to_owned(),
            );
        }
        let mut counts: BTreeMap<usize, u64> = BTreeMap::new();
        counts.insert(node, 1);
        let mut total: u64 = 1;
        for child in self.graph.nodes[node].same.clone() {
            for (inner, count) in self.closure(child)? {
                *counts.entry(inner).or_default() += count;
                total = total.saturating_add(count);
            }
            if total > MAX_SCHEMA_VISITS {
                return Err(too_costly());
            }
        }
        self.visiting.remove(&node);
        let closure: Vec<(usize, u64)> = counts.into_iter().collect();
        self.closures.insert(node, closure.clone());
        Ok(closure)
    }

    /// The most visits along one path into a value from a location `node` applies at, with
    /// `depth` more levels of the value.
    fn path(&mut self, node: usize, depth: usize) -> Result<u64, Refusal> {
        if let Some(visits) = self.paths.get(&(node, depth)) {
            return Ok(*visits);
        }
        let closure = self.closure(node)?;
        let here: u64 = closure.iter().map(|(_, count)| *count).sum();
        let mut deepest = 0u64;
        if depth > 0 {
            for step in self.steps(&closure) {
                let mut visits = 0u64;
                for (member, count) in &closure {
                    for child in self.children(*member, &step) {
                        let below = self.path(child, depth - 1)?;
                        visits = visits.saturating_add(below.saturating_mul(*count));
                        if visits > MAX_SCHEMA_VISITS {
                            return Err(too_costly());
                        }
                    }
                }
                deepest = deepest.max(visits);
            }
        }
        let visits = here.saturating_add(deepest);
        if visits > MAX_SCHEMA_VISITS {
            return Err(too_costly());
        }
        self.paths.insert((node, depth), visits);
        Ok(visits)
    }

    /// The steps worth trying from a location the nodes of `closure` apply at.
    fn steps(&self, closure: &[(usize, u64)]) -> Vec<Step> {
        let mut steps = BTreeSet::new();
        let mut prefix = 0;
        let mut members = false;
        let mut items = false;
        for (node, _) in closure {
            let node = &self.graph.nodes[*node];
            for (name, _) in &node.properties {
                steps.insert(Step::Member(name.clone()));
            }
            members |= node.additional.is_some() || !node.any_member.is_empty();
            prefix = prefix.max(node.prefix.len());
            items |= !node.rest.is_empty() || !node.any_item.is_empty();
        }
        if members {
            steps.insert(Step::OtherMember);
        }
        steps.extend((0..prefix).map(Step::Item));
        if items {
            steps.insert(Step::OtherItem);
        }
        steps.into_iter().collect()
    }

    /// The subschemas of `node` that apply one `step` down.
    fn children(&self, node: usize, step: &Step) -> Vec<usize> {
        let node = &self.graph.nodes[node];
        let mut children = Vec::new();
        match step {
            Step::Member(name) => {
                match node.properties.iter().find(|(member, _)| member == name) {
                    Some((_, child)) => children.push(*child),
                    None => children.extend(node.additional),
                }
                children.extend(&node.any_member);
            }
            Step::OtherMember => {
                children.extend(node.additional);
                children.extend(&node.any_member);
            }
            Step::Item(index) => {
                match node.prefix.get(*index) {
                    Some(child) => children.push(*child),
                    None => children.extend(&node.rest),
                }
                children.extend(&node.any_item);
            }
            Step::OtherItem => {
                children.extend(&node.rest);
                children.extend(&node.any_item);
            }
        }
        children
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Map};

    use super::*;

    /// `levels` definitions, each an `anyOf` of two references to the next.
    fn doubling(levels: usize) -> Value {
        let mut defs = Map::new();
        for level in 0..levels {
            let next = format!("#/$defs/a{}", level + 1);
            defs.insert(
                format!("a{level}"),
                json!({"anyOf": [{"$ref": next}, {"$ref": next}]}),
            );
        }
        defs.insert(
            format!("a{levels}"),
            json!({"type": "string", "minLength": 5}),
        );
        json!({"type": "object", "$defs": defs, "properties": {"x": {"$ref": "#/$defs/a0"}}})
    }

    #[test]
    fn ordinary_schemas_pass() {
        for schema in [
            json!({"type": "object"}),
            json!(true),
            json!({"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": "array", "items": {"type": "integer"}}}, "required": ["a"]}),
            // A tree of nodes: one reference back per level.
            json!({"type": "object", "$defs": {"node": {"type": "object", "properties": {"name": {"type": "string"}, "children": {"type": "array", "items": {"$ref": "#/$defs/node"}}}}}, "properties": {"root": {"$ref": "#/$defs/node"}}}),
            // A binary tree: two references back, into different members.
            json!({"type": "object", "$defs": {"t": {"type": "object", "properties": {"left": {"$ref": "#/$defs/t"}, "right": {"$ref": "#/$defs/t"}}}}, "properties": {"t": {"$ref": "#/$defs/t"}}}),
            // Any JSON value: back references under items and under additionalProperties.
            json!({"type": "object", "$defs": {"v": {"anyOf": [{"type": "string"}, {"type": "number"}, {"type": "array", "items": {"$ref": "#/$defs/v"}}, {"type": "object", "additionalProperties": {"$ref": "#/$defs/v"}}]}}, "properties": {"value": {"$ref": "#/$defs/v"}}}),
            // Anchors, percent-encoded and escaped pointers, the root.
            json!({"type": "object", "$defs": {"a b": {"$anchor": "ab", "type": "string"}, "c/d": {"type": "integer"}}, "properties": {"x": {"$ref": "#ab"}, "y": {"$ref": "#/$defs/a%20b"}, "z": {"$ref": "#/$defs/c~1d"}, "self": {"$ref": "#"}}}),
            doubling(8),
        ] {
            assert_eq!(check_cost(&schema), Ok(()), "{schema}");
        }
    }

    #[test]
    fn schemas_whose_errors_grow_exponentially_are_refused() {
        let error = check_cost(&doubling(30)).unwrap_err();
        assert!(error.contains("more than 4096 times"), "{error}");
        // Recursion that checks the same member twice per level.
        let recursive = json!({"type": "object", "$defs": {"n": {"anyOf": [
            {"type": "object", "properties": {"c": {"$ref": "#/$defs/n"}}},
            {"type": "object", "properties": {"c": {"$ref": "#/$defs/n"}}}
        ]}}, "properties": {"x": {"$ref": "#/$defs/n"}}});
        assert!(check_cost(&recursive).is_err());
        // The same through allOf and an item.
        let items = json!({"type": "object", "$defs": {"n": {"allOf": [
            {"items": {"$ref": "#/$defs/n"}},
            {"contains": {"$ref": "#/$defs/n"}}
        ]}}, "properties": {"x": {"$ref": "#/$defs/n"}}});
        assert!(check_cost(&items).is_err());
        // Wide in place: many copies at one location.
        let wide = json!({"type": "object", "$defs": {"w": {"anyOf": vec![json!({"$ref": "#/$defs/v"}); 70]}, "v": {"anyOf": vec![json!({"type": "string"}); 70]}}, "properties": {"x": {"$ref": "#/$defs/w"}}});
        assert!(check_cost(&wide).is_err());
    }

    #[test]
    fn references_that_cannot_be_followed_or_loop_in_place_are_refused() {
        for (schema, reason) in [
            (json!({"type": "object", "$ref": "#"}), "refers to itself"),
            (
                json!({"type": "object", "properties": {"x": {"$ref": "#/$defs/a"}}, "$defs": {"a": {"anyOf": [{"type": "string"}, {"$ref": "#/$defs/a"}]}}}),
                "refers to itself",
            ),
            (
                json!({"type": "object", "properties": {"x": {"$ref": "other.json#/a"}}}),
                "cannot be followed",
            ),
            (
                json!({"type": "object", "properties": {"x": {"$ref": "#/nowhere"}}}),
                "cannot be followed",
            ),
            (
                json!({"type": "object", "properties": {"x": {"$id": "urn:x", "type": "string"}}}),
                "$id",
            ),
            (
                json!({"type": "object", "properties": {"x": {"$ref": "#/$defs/%zz"}}}),
                "cannot be followed",
            ),
        ] {
            let error = check_cost(&schema).unwrap_err();
            assert!(error.contains(reason), "{schema}: {error}");
        }
    }

    #[test]
    fn dynamic_references_go_to_every_dynamic_anchor() {
        let schema = json!({"type": "object", "$dynamicAnchor": "node", "properties": {"children": {"type": "array", "items": {"$dynamicRef": "#node"}}}});
        assert_eq!(check_cost(&schema), Ok(()));
        let doubled = json!({"type": "object", "$dynamicAnchor": "node", "properties": {"c": {"anyOf": [{"$dynamicRef": "#node"}, {"$dynamicRef": "#node"}]}}});
        assert!(check_cost(&doubled).is_err());
    }
}
