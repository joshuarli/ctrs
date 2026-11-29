//! The types of the Docker CLI's `configfile.ConfigFile`, for the warning
//! Docker CLI 29.10.0 prints when a `config.json` value has the wrong JSON
//! kind: Go 1.27's `encoding/json` (on `json/v2`) reports the first such
//! value, by the path of keys and indices that leads to it, and decodes
//! the rest.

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

/// The error `json.Unmarshal` returns for a decoded `config.json` object,
/// if one of its values has the wrong kind for its `ConfigFile` field.
/// Keys match fields exactly, else ignoring case; keys of no field are
/// skipped; `null` fits every field.
pub fn type_error(document: &[(String, Value)]) -> Option<String> {
    check_fields(CONFIG_FILE, document, "")
}

fn check_fields(fields: &[(&str, Type)], entries: &[(String, Value)], path: &str) -> Option<String> {
    for (key, value) in entries {
        let field = fields.iter().find(|(name, _)| name == key).or_else(|| fields.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)));
        let Some((_, ty)) = field else { continue };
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
    }
}
