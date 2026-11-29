//! The types of the Docker CLI's `configfile.ConfigFile`, and how Go 1.27's
//! `encoding/json` (on `json/v2`) decodes a `config.json` into them: the
//! values Docker CLI 29.10.0 uses, and the warning it prints when a value
//! has the wrong JSON kind, which names the first such value by the path
//! of keys and indices that leads to it.

use super::value::Value;

/// A Go type a `config.json` value decodes into.
#[derive(Clone, Copy)]
enum Type {
    Str,
    Strings,
    StrMap,
    Struct(&'static str, &'static [(&'static str, Type)]),
    /// `map[string]T`, named as Go names it.
    Map(&'static str, &'static Type),
}

const AUTH_CONFIG: Type = Type::Struct("types.AuthConfig", &[("username", Type::Str), ("password", Type::Str), ("auth", Type::Str), ("serveraddress", Type::Str), ("identitytoken", Type::Str), ("registrytoken", Type::Str)]);
const PROXY_CONFIG: Type = Type::Struct("configfile.ProxyConfig", &[("httpProxy", Type::Str), ("httpsProxy", Type::Str), ("noProxy", Type::Str), ("ftpProxy", Type::Str), ("allProxy", Type::Str)]);

const CONFIG_FILE: &[(&str, Type)] = &[
    ("auths", Type::Map("map[string]types.AuthConfig", &AUTH_CONFIG)),
    ("HttpHeaders", Type::StrMap),
    ("psFormat", Type::Str),
    ("imagesFormat", Type::Str),
    ("networksFormat", Type::Str),
    ("pluginsFormat", Type::Str),
    ("volumesFormat", Type::Str),
    ("statsFormat", Type::Str),
    ("detachKeys", Type::Str),
    ("credsStore", Type::Str),
    ("credHelpers", Type::StrMap),
    ("serviceInspectFormat", Type::Str),
    ("servicesFormat", Type::Str),
    ("tasksFormat", Type::Str),
    ("secretFormat", Type::Str),
    ("configFormat", Type::Str),
    ("nodesFormat", Type::Str),
    ("pruneFilters", Type::Strings),
    ("proxies", Type::Map("map[string]configfile.ProxyConfig", &PROXY_CONFIG)),
    ("currentContext", Type::Str),
    ("cliPluginsExtraDirs", Type::Strings),
    ("plugins", Type::Map("map[string]map[string]string", &Type::StrMap)),
    ("aliases", Type::StrMap),
    ("features", Type::StrMap),
];

impl Type {
    fn go_name(self) -> &'static str {
        match self {
            Type::Str => "string",
            Type::Strings => "[]string",
            Type::StrMap => "map[string]string",
            Type::Struct(name, _) | Type::Map(name, _) => name,
        }
    }
}

/// The `ConfigFile` fields Go decodes `document` into, by their JSON
/// names, leaving out those no member sets or `null` clears. `document`
/// holds every member in order ([`super::value::decode_members`]): each
/// member sets the field it names, so a later member wins, and members of
/// a map field add to its map. `null` leaves a string or struct as it was
/// and clears a map or list; a value of the wrong kind leaves the field
/// as it was (the loader warns), except in a map or list, where it is the
/// element type's zero value.
pub fn decode(document: &[(String, Value)]) -> Vec<(String, Value)> {
    let Value::Map(fields) = decode_struct(CONFIG_FILE, None, document) else { unreachable!("a struct decodes to a map") };
    fields
}

/// A `config.json`'s bytes decoded as [`decode`] decodes them, as serde's
/// value; a document that is not an object is returned as it is.
pub fn decode_serde(bytes: &[u8]) -> Result<serde_json::Value, String> {
    let (value, _) = super::value::decode_members(bytes).map_err(|e| e.text())?;
    let decoded = match value {
        Value::Map(entries) => Value::Map(decode(&entries)),
        other => other,
    };
    Ok(serde_json::from_str(&decoded.to_json()).expect("a decoded config.json is JSON"))
}

/// The field a member named `key` decodes into: the field of that JSON
/// name, else one whose name equals it ignoring case.
fn field_for<'f>(fields: &'f [(&'static str, Type)], key: &str) -> Option<&'f (&'static str, Type)> {
    fields.iter().find(|(name, _)| *name == key).or_else(|| fields.iter().find(|(name, _)| super::value::json_name_folds(key, name)))
}

fn decode_struct(fields: &[(&'static str, Type)], current: Option<Value>, entries: &[(String, Value)]) -> Value {
    let mut out = match current {
        Some(Value::Map(set)) => set,
        _ => Vec::new(),
    };
    for (key, raw) in entries {
        let Some((name, ty)) = field_for(fields, key) else { continue };
        let at = out.iter().position(|(n, _)| n == name);
        let previous = at.map(|i| out[i].1.clone());
        match (decode_value(*ty, previous, raw), at) {
            (Some(v), Some(i)) => out[i].1 = v,
            (Some(v), None) => out.push(((*name).to_owned(), v)),
            (None, Some(i)) => {
                out.remove(i);
            }
            (None, None) => {}
        }
    }
    Value::Map(out)
}

/// What Go leaves in a field of type `ty` holding `current` after it
/// decodes `raw` into it; `None` is the zero value.
fn decode_value(ty: Type, current: Option<Value>, raw: &Value) -> Option<Value> {
    match (ty, raw) {
        (Type::Str | Type::Struct(..), Value::Nil) => current,
        (Type::Strings | Type::StrMap | Type::Map(..), Value::Nil) => None,
        (Type::Str, Value::Str(_)) => Some(raw.clone()),
        (Type::Strings, Value::List(items)) => Some(Value::List(items.iter().map(|item| decode_value(Type::Str, None, item).unwrap_or_else(|| Value::str(""))).collect())),
        (Type::StrMap, Value::Map(entries)) => Some(merge(current, entries, |v| decode_value(Type::Str, None, v).unwrap_or_else(|| Value::str("")))),
        (Type::Map(_, elem), Value::Map(entries)) => Some(merge(current, entries, |v| decode_value(*elem, None, v).unwrap_or_else(|| zero(*elem)))),
        (Type::Struct(_, fields), Value::Map(entries)) => Some(decode_struct(fields, current, entries)),
        _ => current,
    }
}

fn zero(ty: Type) -> Value {
    match ty {
        Type::Str => Value::str(""),
        Type::Struct(..) => Value::Map(Vec::new()),
        Type::Strings | Type::StrMap | Type::Map(..) => Value::Nil,
    }
}

/// A map field after a member adds `entries` to it: a key already there
/// takes the new element, decoded afresh, as Go's map decoding does.
fn merge(current: Option<Value>, entries: &[(String, Value)], element: impl Fn(&Value) -> Value) -> Value {
    let mut out = match current {
        Some(Value::Map(set)) => set,
        _ => Vec::new(),
    };
    for (key, raw) in entries {
        let value = element(raw);
        match out.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => out.push((key.clone(), value)),
        }
    }
    Value::Map(out)
}

/// Whether the member `key` decodes into the `ConfigFile` field `name`.
pub fn names_field(key: &str, name: &str) -> bool {
    field_for(CONFIG_FILE, key).is_some_and(|(n, _)| *n == name)
}

/// The members a `ConfigFile` map field of `document` holds raw, merged as
/// [`decode`] merges them (a later member's element replaces an earlier
/// one's), with every element kept as the file has it.
pub fn raw_map(document: &[(String, Value)], name: &str) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for (key, raw) in document {
        if !names_field(key, name) {
            continue;
        }
        match raw {
            Value::Nil => out.clear(),
            Value::Map(entries) => {
                for (k, v) in entries {
                    match out.iter_mut().find(|(o, _)| o == k) {
                        Some(slot) => slot.1 = v.clone(),
                        None => out.push((k.clone(), v.clone())),
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The error `json.Unmarshal` returns for a decoded `config.json` object,
/// if one of its values has the wrong kind for its `ConfigFile` field.
/// Keys match fields as [`decode`] matches them; keys of no field are
/// skipped; `null` fits every field.
pub fn type_error(document: &[(String, Value)]) -> Option<String> {
    check_fields(CONFIG_FILE, document, "")
}

fn check_fields(fields: &[(&'static str, Type)], entries: &[(String, Value)], path: &str) -> Option<String> {
    for (key, value) in entries {
        let Some((_, ty)) = field_for(fields, key) else { continue };
        let at = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
        if let Some(error) = check(*ty, value, &at) {
            return Some(error);
        }
    }
    None
}

fn check(ty: Type, value: &Value, path: &str) -> Option<String> {
    let fits = match (ty, value) {
        (_, Value::Nil) => return None,
        (Type::Str, Value::Str(_)) => true,
        (Type::Strings, Value::List(items)) => return items.iter().enumerate().find_map(|(i, item)| check(Type::Str, item, &format!("{path}.{i}"))),
        (Type::StrMap, Value::Map(entries)) => return entries.iter().find_map(|(k, v)| check(Type::Str, v, &format!("{path}.{k}"))),
        (Type::Map(_, elem), Value::Map(entries)) => return entries.iter().find_map(|(k, v)| check(*elem, v, &format!("{path}.{k}"))),
        (Type::Struct(_, fields), Value::Map(entries)) => return check_fields(fields, entries, path),
        _ => false,
    };
    if fits {
        return None;
    }
    let last = path.rsplit('.').next().unwrap_or(path);
    let into = if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) { "" } else { "Go struct field " };
    Some(format!("json: cannot unmarshal {} into {into}ConfigFile.{path} of type {}", value.json_kind(), ty.go_name()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(text: &str) -> Option<String> {
        let Ok((Value::Map(entries), _)) = super::super::value::decode(text.as_bytes()) else { panic!("{text} is not an object") };
        type_error(&entries)
    }

    /// What Docker CLI 29.10.0 used, for each document, as it decoded it.
    #[test]
    fn members_decode_into_fields_as_go_decodes_them() {
        let decoded = |text: &str| {
            let Ok((Value::Map(entries), _)) = super::super::value::decode_members(text.as_bytes()) else { panic!("{text} is not an object") };
            Value::Map(decode(&entries)).to_json()
        };
        assert_eq!(decoded(r#"{"PSFORMAT": "a", "psFormat": "b", "PsFormat": "c"}"#), r#"{"psFormat":"c"}"#, "the last member that names the field wins");
        assert_eq!(decoded("{\"p\u{17f}Format\": \"a\", \"ps_format\": \"b\"}"), r#"{"psFormat":"a"}"#, "Unicode simple folding, delimiters kept");
        assert_eq!(decoded(r#"{"psFormat": "a", "PSFORMAT": null, "imagesFormat": "b", "imagesFormat": 1}"#), r#"{"psFormat":"a","imagesFormat":"b"}"#, "null and a misfit leave a string as it was");
        assert_eq!(decoded(r#"{"HttpHeaders": {"A": "1"}, "httpheaders": {"B": 2, "A": null}}"#), r#"{"HttpHeaders":{"A":"","B":""}}"#, "members add to one map; a misfit element is its zero value");
        assert_eq!(decoded(r#"{"HttpHeaders": {"A": "1"}, "HTTPHEADERS": null}"#), "{}", "null clears a map");
        assert_eq!(decoded(r#"{"auths": {"r": {"AUTH": "x", "Email": "e"}}, "Auths": {"s": null}}"#), r#"{"auths":{"r":{"auth":"x"},"s":{}}}"#, "struct elements decode their own fields");
        assert_eq!(decoded(r#"{"cliPluginsExtraDirs": ["/a"], "CLIPLUGINSEXTRADIRS": [1, "/b"]}"#), r#"{"cliPluginsExtraDirs":["","/b"]}"#, "a list member replaces the list");
    }

    #[test]
    fn the_first_misfit_value_is_named_by_its_path() {
        assert_eq!(error(r#"{"psFormat": 1}"#).as_deref(), Some("json: cannot unmarshal number into Go struct field ConfigFile.psFormat of type string"));
        assert_eq!(error(r#"{"PSFORMAT": true}"#).as_deref(), Some("json: cannot unmarshal bool into Go struct field ConfigFile.PSFORMAT of type string"));
        assert_eq!(error(r#"{"auths": {"x": {"auth": 1}}}"#).as_deref(), Some("json: cannot unmarshal number into Go struct field ConfigFile.auths.x.auth of type string"));
        assert_eq!(error(r#"{"auths": {"123": 1}}"#).as_deref(), Some("json: cannot unmarshal number into ConfigFile.auths.123 of type types.AuthConfig"));
        assert_eq!(error(r#"{"cliPluginsExtraDirs": ["/a", 1]}"#).as_deref(), Some("json: cannot unmarshal number into ConfigFile.cliPluginsExtraDirs.1 of type string"));
        assert_eq!(error(r#"{"proxies": []}"#).as_deref(), Some("json: cannot unmarshal array into Go struct field ConfigFile.proxies of type map[string]configfile.ProxyConfig"));
        assert_eq!(error(r#"{"unknown": 1, "psFormat": "a", "psFormat": 2, "aliases": 3}"#).as_deref(), Some("json: cannot unmarshal number into Go struct field ConfigFile.psFormat of type string"));
        assert_eq!(error(r#"{"auths": {"x": null}, "psFormat": null, "plugins": {"p": {"k": "v"}}}"#), None);
        let Ok((Value::Map(repeated), _)) = super::super::value::decode_members(br#"{"psFormat": 1, "psFormat": "a"}"#) else { panic!("an object") };
        assert_eq!(type_error(&repeated).as_deref(), Some("json: cannot unmarshal number into Go struct field ConfigFile.psFormat of type string"), "a misfit member a later one replaces is still reported");
    }
}
