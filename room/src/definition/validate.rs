//! Validate each source before merging so unsupported parents cannot be hidden.
use crate::definition::{Command, Diagnostic, Plan};
use serde_json::{Map, Value};

pub(crate) struct Fragment {
    pub value: Map<String, Value>,
    pub parents: Vec<String>,
}

pub(crate) fn validate(value: Value, source: &str) -> Result<Fragment, Diagnostic> {
    let fail = |code: &'static str, field: &str| {
        Diagnostic::new(
            code,
            source,
            format!("invalid or unsupported field: {field}"),
        )
    };
    let Some(object) = value.as_object() else {
        return Err(fail("invalid_type", "document (expected object)"));
    };
    for (key, value) in object {
        match key.as_str() {
            "name" | "$schema" => {
                string(value).ok_or_else(|| fail("invalid_type", key))?;
            }
            "image" => {
                let image = string(value).ok_or_else(|| fail("invalid_type", key))?;
                if !image_reference(image) {
                    return Err(fail("invalid_image", key));
                }
            }
            "workspaceFolder" | "remoteUser" | "userEnvProbe" | "shutdownAction" | "waitFor" => {
                let expected = match key.as_str() {
                    "workspaceFolder" => "/workspace",
                    "remoteUser" => "1000",
                    "waitFor" => "postCreateCommand",
                    _ => "none",
                };
                let s = string(value).ok_or_else(|| fail("invalid_type", key))?;
                if s != expected {
                    return Err(fail("unsupported_value", key));
                }
            }
            "updateRemoteUserUID" | "overrideCommand" => {
                let b = value.as_bool().ok_or_else(|| fail("invalid_type", key))?;
                if b != (key == "overrideCommand") {
                    return Err(fail("unsupported_value", key));
                }
            }
            "containerEnv" => {
                let vars = value.as_object().ok_or_else(|| fail("invalid_type", key))?;
                for (name, value) in vars {
                    if !env_name(name) {
                        return Err(fail("invalid_env_name", key));
                    }
                    if reserved_env(name) {
                        return Err(Diagnostic::new(
                            "reserved_env",
                            source,
                            format!("runtime-owned variable: {name}"),
                        ));
                    }
                    string(value).ok_or_else(|| fail("invalid_type", key))?;
                }
            }
            "forwardPorts" => {
                let ports = value.as_array().ok_or_else(|| fail("invalid_type", key))?;
                if ports.len() > 16
                    || ports
                        .iter()
                        .any(|p| !p.as_u64().is_some_and(|n| (1..=65535).contains(&n)))
                {
                    return Err(fail("invalid_ports", key));
                }
            }
            "postCreateCommand" | "postStartCommand" => {
                command(value).ok_or_else(|| fail("unsupported_value", key))?;
            }
            "customizations" => {
                let namespaces = value.as_object().ok_or_else(|| fail("invalid_type", key))?;
                for (namespace, data) in namespaces {
                    let map = data
                        .as_object()
                        .ok_or_else(|| fail("invalid_type", "customizations namespace"))?;
                    if namespace == crate::definition::wire::NAMESPACE
                        || namespace == crate::definition::wire::LEGACY_NAMESPACE
                    {
                        if namespaces.contains_key(crate::definition::wire::NAMESPACE)
                            && namespaces.contains_key(crate::definition::wire::LEGACY_NAMESPACE)
                        {
                            return Err(fail(
                                "unsupported_field",
                                "customizations.kai and customizations.room together",
                            ));
                        }
                        if map.get("version").and_then(Value::as_u64) != Some(1) {
                            return Err(fail("unsupported_value", "customizations.kai.version"));
                        }
                        for (k, v) in map {
                            match k.as_str() {
                                "version" => (),
                                "extends" => {
                                    let refs = v.as_array().ok_or_else(|| {
                                        fail("invalid_type", "customizations.kai.extends")
                                    })?;
                                    for r in refs {
                                        string(r).ok_or_else(|| {
                                            fail("invalid_type", "customizations.kai.extends")
                                        })?;
                                    }
                                }
                                _ => return Err(fail("unsupported_field", "customizations.kai")),
                            }
                        }
                    }
                }
            }
            _ => return Err(fail("unsupported_field", key)),
        }
        // Hooks deliberately permit shell expansion; other tool namespaces are
        // opaque, unapplied data. No Dev Container variable interpolation runs.
        if !matches!(
            key.as_str(),
            "postCreateCommand" | "postStartCommand" | "customizations" | "$schema"
        ) && substitutions(value)
        {
            return Err(fail("unsupported_value", key));
        }
    }
    let parents = object
        .get("customizations")
        .and_then(|v| {
            v.get(crate::definition::wire::NAMESPACE)
                .or_else(|| v.get(crate::definition::wire::LEGACY_NAMESPACE))
        })
        .and_then(|v| v.get("extends"))
        .and_then(Value::as_array)
        .map(|refs| {
            refs.iter()
                .map(|v| v.as_str().expect("validated string").to_owned())
                .collect()
        })
        .unwrap_or_default();
    Ok(Fragment {
        value: object.clone(),
        parents,
    })
}

fn string(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.contains('\0'))
}
fn substitutions(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains("${"),
        Value::Array(a) => a.iter().any(substitutions),
        Value::Object(o) => o.iter().any(|(k, v)| k.contains("${") || substitutions(v)),
        _ => false,
    }
}
fn env_name(s: &str) -> bool {
    let mut chars = s.bytes();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}
fn reserved_env(s: &str) -> bool {
    s.starts_with("KAI_")
        || s.starts_with("MICROVM_")
        || matches!(
            s,
            "HOME"
                | "USER"
                | "LOGNAME"
                | "UID"
                | "GID"
                | "SHELL"
                | "PWD"
                | "OLDPWD"
                | "XDG_CONFIG_HOME"
                | "XDG_CACHE_HOME"
                | "XDG_DATA_HOME"
                | "XDG_RUNTIME_DIR"
                | "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
        )
}

// A bounded OCI/Docker name grammar, followed by a mandatory sha256 digest.
// No schemes, paths, credentials, whitespace, interpolation or shell syntax.
fn image_reference(s: &str) -> bool {
    let Some((name, digest)) = s.split_once("@sha256:") else {
        return false;
    };
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || name.len() > 255
    {
        return false;
    }
    let (repo, tag) = match name.rfind(':') {
        Some(n) if !name[n..].contains('/') => (&name[..n], Some(&name[n + 1..])),
        _ => (name, None),
    };
    if let Some(tag) = tag
        && (tag.is_empty()
            || tag.len() > 128
            || !tag
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
            || !tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')))
    {
        return false;
    }
    let mut parts: Vec<_> = repo.split('/').collect();
    if parts.len() > 1
        && (parts[0].contains('.') || parts[0].contains(':') || parts[0] == "localhost")
    {
        let host = parts.remove(0);
        let (host, port) = host
            .split_once(':')
            .map_or((host, None), |(h, p)| (h, Some(p)));
        if host.split('.').any(|label| {
            label.is_empty()
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) || port.is_some_and(|p| {
            p.is_empty()
                || !p.bytes().all(|b| b.is_ascii_digit())
                || !p.parse::<u16>().is_ok_and(|n| n > 0)
        }) {
            return false;
        }
    }
    !parts.is_empty() && parts.iter().all(|p| repository_component(p))
}
fn repository_component(s: &str) -> bool {
    let b = s.as_bytes();
    let alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    if b.is_empty() || !alnum(b[0]) {
        return false;
    }
    let mut i = 1;
    while i < b.len() {
        if alnum(b[i]) {
            i += 1;
            continue;
        }
        match b[i] {
            b'.' => i += 1,
            b'_' => {
                i += 1;
                if b.get(i) == Some(&b'_') {
                    i += 1;
                }
            }
            b'-' => {
                while b.get(i) == Some(&b'-') {
                    i += 1;
                }
            }
            _ => return false,
        }
        if i == b.len() || !alnum(b[i]) {
            return false;
        }
    }
    true
}
fn command(value: &Value) -> Option<Command> {
    if let Some(s) = string(value) {
        return Some(Command::Shell(s.to_owned()));
    }
    let array = value.as_array()?;
    if array.is_empty() {
        return None;
    }
    let argv = array
        .iter()
        .map(|v| string(v).map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    if argv[0].is_empty() {
        return None;
    }
    Some(Command::Argv(argv))
}

pub(crate) fn merge(plan: &mut Plan, fragment: &Fragment, source: &str) -> Result<(), Diagnostic> {
    for (key, value) in &fragment.value {
        match key.as_str() {
            "name" => plan.name = value.as_str().expect("validated").into(),
            "image" => plan.image = value.as_str().expect("validated").into(),
            "containerEnv" => {
                for (key, value) in value.as_object().expect("validated") {
                    plan.container_env
                        .insert(key.clone(), value.as_str().expect("validated").into());
                }
            }
            "forwardPorts" => {
                for port in value.as_array().expect("validated") {
                    let port = port.as_u64().expect("validated") as u16;
                    if !plan.forward_ports.contains(&port) {
                        plan.forward_ports.push(port);
                    }
                }
            }
            "postCreateCommand" => plan
                .post_create_commands
                .push(command(value).expect("validated")),
            "postStartCommand" => plan
                .post_start_commands
                .push(command(value).expect("validated")),
            "customizations" => {
                for (ns, data) in value.as_object().expect("validated") {
                    if ns != crate::definition::wire::NAMESPACE
                        && ns != crate::definition::wire::LEGACY_NAMESPACE
                    {
                        plan.unapplied_customizations
                            .insert(ns.clone(), data.clone());
                    }
                }
            }
            _ => (), // Fixed-value fields were validated; defaults are identical.
        }
    }
    if plan.forward_ports.len() > 16 {
        return Err(Diagnostic::new(
            "limit",
            source,
            "composed forwardPorts exceeds 16",
        ));
    }
    Ok(())
}
