// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

use std::sync::Arc;

use adbc_core::error::Result;
use adbc_core::options::{OptionDatabase, OptionValue};
use url::Url;

use crate::error::invalid_argument;

pub const DEFAULT_PAGE_SIZE: usize = 10_000;
pub const MAX_PAGE_SIZE: usize = 65_536;

#[derive(Clone, Debug)]
pub struct DriverConfig {
    pub base_url: Url,
    pub token: Arc<str>,
    pub page_size: usize,
}

impl DriverConfig {
    pub fn endpoint(&self, path: &str) -> Result<Url> {
        let mut url = self.base_url.clone();
        let base_path = self.base_url.path().trim_end_matches('/');
        let joined = if path.starts_with('/') {
            format!("{base_path}{path}")
        } else {
            format!("{base_path}/{path}")
        };
        url.set_path(if joined.is_empty() { "/" } else { &joined });
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    /// Resolve `x-shirokuma-next-page`. The server sends a relative URL on the
    /// same service. Accept only same-origin page-result links so the bearer
    /// token is never sent to an arbitrary host.
    pub fn resolve_page_link(&self, link: &str) -> Result<Url> {
        let link = link.trim();
        if link.is_empty() {
            return Err(crate::error::invalid_data("x-shirokuma-next-page is empty"));
        }
        let resolved = self
            .base_url
            .join(link)
            .map_err(|_| crate::error::invalid_data("x-shirokuma-next-page is not a valid URL"))?;
        let same_origin = resolved.scheme() == self.base_url.scheme()
            && resolved.host_str() == self.base_url.host_str()
            && resolved.port_or_known_default() == self.base_url.port_or_known_default();
        if !same_origin {
            return Err(crate::error::invalid_data(
                "x-shirokuma-next-page points to a different origin",
            ));
        }
        if resolved.username() != "" || resolved.password().is_some() {
            return Err(crate::error::invalid_data(
                "x-shirokuma-next-page must not contain credentials",
            ));
        }
        let base_path = self.base_url.path().trim_end_matches('/');
        let path = resolved.path();
        let allowed = path.starts_with("/v1/query-results/")
            || (!base_path.is_empty()
                && path
                    .strip_prefix(base_path)
                    .is_some_and(|rest| rest.starts_with("/v1/query-results/")));
        if !allowed {
            return Err(crate::error::invalid_data(
                "x-shirokuma-next-page is not a query-results page link",
            ));
        }
        Ok(resolved)
    }
}

fn value_as_string(value: &OptionValue) -> Option<String> {
    match value {
        OptionValue::String(text) => Some(text.clone()),
        OptionValue::Bytes(bytes) => String::from_utf8(bytes.clone()).ok(),
        _ => None,
    }
}

fn parse_page_size(value: &OptionValue) -> Result<usize> {
    let parsed: i64 = match value {
        OptionValue::Int(n) => *n,
        OptionValue::Double(_) => {
            return Err(invalid_argument("page_size must be an integer"));
        }
        _ => value_as_string(value)
            .and_then(|s| s.trim().parse::<i64>().ok())
            .ok_or_else(|| invalid_argument("page_size must be an integer"))?,
    };
    if parsed < 1 || parsed > MAX_PAGE_SIZE as i64 {
        return Err(invalid_argument(format!(
            "page_size must be between 1 and {MAX_PAGE_SIZE}"
        )));
    }
    Ok(parsed as usize)
}

pub fn parse_uri(text: &str) -> Result<Url> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(invalid_argument("uri must not be empty"));
    }
    let url =
        Url::parse(trimmed).map_err(|_| invalid_argument("uri must be an absolute http(s) URL"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid_argument("uri must use http or https"));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(invalid_argument("uri must include a host"));
    }
    if url.username() != "" || url.password().is_some() {
        return Err(invalid_argument("uri must not contain credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid_argument("uri must not contain a query or fragment"));
    }
    Ok(url)
}

pub fn build_config(
    options: impl IntoIterator<Item = (OptionDatabase, OptionValue)>,
) -> Result<DriverConfig> {
    let mut uri: Option<Url> = None;
    let mut token: Option<String> = None;
    let mut page_size = DEFAULT_PAGE_SIZE;

    for (key, value) in options {
        let name = key.as_ref();
        match name {
            "uri" => {
                let Some(text) = value_as_string(&value) else {
                    return Err(invalid_argument("uri must be a string"));
                };
                uri = Some(parse_uri(&text)?);
            }
            "token" => {
                let Some(text) = value_as_string(&value) else {
                    return Err(invalid_argument("token must be a string"));
                };
                token = Some(text);
            }
            "page_size" | "adbc.shirokumalh.page_size" => {
                page_size = parse_page_size(&value)?;
            }
            // The driver manager consumes these before calling the driver.
            // Tolerating them also keeps direct native option callers simple.
            "driver" | "entrypoint" | "profile" | "load_flags" => {}
            _ => {
                return Err(invalid_argument(format!(
                    "unknown database option '{name}'"
                )));
            }
        }
    }

    let base_url = uri.ok_or_else(|| invalid_argument("database option 'uri' is required"))?;
    let token = token.ok_or_else(|| invalid_argument("database option 'token' is required"))?;
    if token.is_empty() {
        return Err(invalid_argument(
            "database option 'token' must not be empty",
        ));
    }
    if token.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(invalid_argument(
            "database option 'token' contains invalid characters",
        ));
    }
    Ok(DriverConfig {
        base_url,
        token: Arc::from(token),
        page_size,
    })
}

pub fn page_size_from_value(value: &OptionValue) -> Result<usize> {
    parse_page_size(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use adbc_core::options::{OptionDatabase, OptionValue};

    fn config(uri: &str, token: &str) -> DriverConfig {
        build_config([
            (OptionDatabase::Uri, OptionValue::String(uri.to_owned())),
            (
                OptionDatabase::Other("token".to_owned()),
                OptionValue::String(token.to_owned()),
            ),
        ])
        .expect("valid config")
    }

    #[test]
    fn parses_defaults_and_endpoints() {
        let cfg = config("https://edge.example/base/", "lhpat_test");
        assert_eq!(cfg.page_size, DEFAULT_PAGE_SIZE);
        let endpoint = cfg.endpoint("/v1/sql").unwrap();
        assert_eq!(endpoint.as_str(), "https://edge.example/base/v1/sql");
    }

    #[test]
    fn validates_required_and_typed_options() {
        assert!(build_config([(OptionDatabase::Uri, "https://edge.example".into())]).is_err());
        assert!(
            build_config([(
                OptionDatabase::Other("token".to_owned()),
                "lhpat_test".into()
            )])
            .is_err()
        );
        assert!(
            build_config([
                (OptionDatabase::Uri, "ftp://edge.example".into()),
                (OptionDatabase::Other("token".to_owned()), "x".into()),
            ])
            .is_err()
        );
        assert!(
            build_config([
                (OptionDatabase::Uri, "https://user:pass@edge.example".into()),
                (OptionDatabase::Other("token".to_owned()), "x".into()),
            ])
            .is_err()
        );
        assert!(
            build_config([
                (OptionDatabase::Uri, "https://edge.example/?x=1".into()),
                (OptionDatabase::Other("token".to_owned()), "x".into()),
            ])
            .is_err()
        );
        assert!(
            build_config([
                (OptionDatabase::Uri, "https://edge.example".into()),
                (OptionDatabase::Other("token".to_owned()), "x\ny".into()),
            ])
            .is_err()
        );
        let cfg = build_config([
            (OptionDatabase::Uri, "https://edge.example".into()),
            (OptionDatabase::Other("token".to_owned()), "x".into()),
            (
                OptionDatabase::Other("page_size".to_owned()),
                OptionValue::Int(7),
            ),
        ])
        .unwrap();
        assert_eq!(cfg.page_size, 7);
        for bad in [0i64, 65_537] {
            assert!(
                build_config([
                    (OptionDatabase::Uri, "https://edge.example".into()),
                    (OptionDatabase::Other("token".to_owned()), "x".into()),
                    (
                        OptionDatabase::Other("page_size".to_owned()),
                        OptionValue::Int(bad),
                    ),
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn validates_next_page_links() {
        let cfg = config("https://edge.example", "lhpat_test");
        let ok = cfg
            .resolve_page_link(
                "/v1/query-results/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/11111111-1111-4111-8111-111111111111/pages/1",
            )
            .unwrap();
        assert_eq!(ok.host_str(), Some("edge.example"));
        assert!(cfg
            .resolve_page_link(
                "https://evil.example/v1/query-results/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/11111111-1111-4111-8111-111111111111/pages/1"
            )
            .is_err());
        assert!(
            cfg.resolve_page_link("http://edge.example/v1/query-results/x/pages/1")
                .is_err()
        );
        assert!(cfg.resolve_page_link("/v1/sql").is_err());
    }
}
