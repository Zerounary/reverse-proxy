use crate::config::{Config, SharedConfig};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, error::Error, net::IpAddr, path::PathBuf, time::Duration};
use tokio::{fs as tokio_fs, time::sleep};

type DynError = Box<dyn Error + Send + Sync>;

#[derive(Debug, Clone, Serialize)]
struct PorkbunAuth<'a> {
    secretapikey: &'a str,
    apikey: &'a str,
}

#[derive(Debug, Deserialize)]
struct PorkbunStatusResponse {
    status: String,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PorkbunSslRetrieveResponse {
    status: String,
    message: Option<String>,
    certificatechain: Option<String>,
    privatekey: Option<String>,
    publickey: Option<String>,
}

#[derive(Debug, Serialize)]
struct PorkbunDnsCreateRequest<'a> {
    secretapikey: &'a str,
    apikey: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    r#type: &'a str,
    content: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct PorkbunDnsRecord {
    id: String,
    name: String,
    r#type: String,
    content: String,
    ttl: String,
    prio: String,
    notes: String,
}

#[derive(Debug, Deserialize)]
struct PorkbunDnsRetrieveResponse {
    status: String,
    message: Option<String>,
    records: Option<Vec<PorkbunDnsRecord>>,
}

#[derive(Debug, Serialize)]
struct PorkbunDnsEditByNameTypeRequest<'a> {
    secretapikey: &'a str,
    apikey: &'a str,
    content: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<u32>,
}

pub async fn ensure_porkbun_ssl_once(config: &Config) -> Result<(), DynError> {
    let Some(porkbun) = config.porkbun.as_ref() else {
        return Ok(());
    };
    let Some(ssl) = porkbun.ssl.as_ref() else {
        return Ok(());
    };
    if !ssl.enabled.unwrap_or(false) {
        return Ok(());
    }

    let client = Client::new();

    let inferred_targets;
    let configured_targets;
    let targets: &HashMap<String, PorkbunSslTargetOrPath> = if ssl.targets.is_empty() {
        inferred_targets = build_porkbun_ssl_targets_from_hosts(config);
        &inferred_targets
    } else {
        configured_targets = ssl
            .targets
            .iter()
            .map(|(domain, target)| {
                (
                    domain.clone(),
                    PorkbunSslTargetOrPath::Config(target.clone()),
                )
            })
            .collect::<HashMap<_, _>>();
        &configured_targets
    };

    for (domain, target) in targets {
        let response = porkbun_ssl_retrieve(&client, &porkbun.api_key, &porkbun.secret_api_key, domain)
            .await?;

        let cert_chain = response
            .certificatechain
            .ok_or_else(|| format!("Missing certificate chain for domain {}", domain))?;
        let private_key = response
            .privatekey
            .ok_or_else(|| format!("Missing private key for domain {}", domain))?;

        let (cert_path, key_path) = match target {
            PorkbunSslTargetOrPath::Config(target) => {
                let cert_path = target
                    .cert_file
                    .clone()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| config.resolved_ssl_cert_path());
                let key_path = target
                    .key_file
                    .clone()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| config.resolved_ssl_key_path());
                (cert_path, key_path)
            }
            PorkbunSslTargetOrPath::PathPair(cert_path, key_path) => {
                (cert_path.clone(), key_path.clone())
            }
        };

        if let Some(parent) = cert_path.parent() {
            tokio_fs::create_dir_all(parent).await.ok();
        }
        if let Some(parent) = key_path.parent() {
            tokio_fs::create_dir_all(parent).await.ok();
        }

        tokio_fs::write(&cert_path, cert_chain).await?;
        tokio_fs::write(&key_path, private_key).await?;
        println!(
            "Porkbun SSL updated for {} (cert: {}, key: {})",
            domain,
            cert_path.display(),
            key_path.display()
        );
    }

    Ok(())
}

pub fn spawn_porkbun_ssl_maintainer(shared_config: SharedConfig) {
    tokio::spawn(async move {
        loop {
            let (enabled, interval, snapshot) = {
                let guard = shared_config.read().await;
                match guard.porkbun.as_ref() {
                    Some(porkbun) => {
                        let ssl = porkbun.ssl.as_ref();
                        (
                            ssl.and_then(|v| v.enabled).unwrap_or(false),
                            ssl.and_then(|v| v.refresh_interval_seconds),
                            guard.clone(),
                        )
                    }
                    None => (false, None, guard.clone()),
                }
            };

            if !enabled {
                sleep(Duration::from_secs(5)).await;
                continue;
            }

            let refresh = interval.unwrap_or(60 * 60 * 12);
            if let Err(err) = ensure_porkbun_ssl_once(&snapshot).await {
                eprintln!("Porkbun SSL refresh failed: {}", err);
            }
            sleep(Duration::from_secs(refresh as u64)).await;
        }
    });
}

pub async fn ensure_porkbun_dns_once(config: &Config) -> Result<(), DynError> {
    let Some(porkbun) = config.porkbun.as_ref() else {
        return Ok(());
    };
    let Some(dns) = porkbun.dns.as_ref() else {
        return Ok(());
    };
    if !dns.enabled.unwrap_or(false) {
        return Ok(());
    }

    let ip_lookup_url = dns
        .public_ip_lookup_url
        .clone()
        .unwrap_or_else(|| "https://api.ipify.org".to_string());

    let client = Client::new();
    let public_ip = fetch_public_ip(&client, &ip_lookup_url).await?;

    let mut zones = dns.zones.clone().unwrap_or_default();
    zones.sort_by(|a, b| b.len().cmp(&a.len()));

    for fqdn in config.hosts.keys() {
        let Some(zone) = find_zone(&zones, fqdn) else {
            continue;
        };
        let subdomain = fqdn_to_subdomain(zone, fqdn);
        let ttl = dns.ttl_seconds.or(Some(600));

        upsert_a_record(
            &client,
            &porkbun.api_key,
            &porkbun.secret_api_key,
            zone,
            subdomain.as_deref(),
            &public_ip.to_string(),
            ttl,
        )
        .await?;

        println!("Porkbun DNS updated for {} -> {}", fqdn, public_ip);
    }

    Ok(())
}

async fn fetch_public_ip(client: &Client, url: &str) -> Result<IpAddr, DynError> {
    let text = client.get(url).send().await?.error_for_status()?.text().await?;
    let ip: IpAddr = text.trim().parse()?;
    Ok(ip)
}

fn find_zone<'a>(zones: &'a [String], fqdn: &str) -> Option<&'a str> {
    let name = fqdn.trim_end_matches('.').to_ascii_lowercase();
    for zone in zones {
        let zone_name = zone.trim_end_matches('.').to_ascii_lowercase();
        if name == zone_name || name.ends_with(&format!(".{}", zone_name)) {
            return Some(zone.as_str());
        }
    }
    None
}

fn fqdn_to_subdomain(zone: &str, fqdn: &str) -> Option<String> {
    let zone = zone.trim_end_matches('.');
    let fqdn = fqdn.trim_end_matches('.');
    if fqdn.eq_ignore_ascii_case(zone) {
        return None;
    }
    let suffix = format!(".{}", zone);
    if fqdn.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase()) {
        let part = fqdn[..fqdn.len() - suffix.len()].to_string();
        if part.is_empty() {
            None
        } else {
            Some(part)
        }
    } else {
        None
    }
}

async fn porkbun_ssl_retrieve(
    client: &Client,
    api_key: &str,
    secret_api_key: &str,
    domain: &str,
) -> Result<PorkbunSslRetrieveResponse, DynError> {
    // check domain if it is a subdomain of any zone contains . > 1
    // if yes, return error

    let root_domain: String = if domain.matches('.').count() > 1 {
        // l.hanfu.lol -> hanfu.lol
        let parts: Vec<&str> = domain.split('.').collect();
        let root = parts[parts.len() - 2..].join(".");
        root.to_string()
    } else {
        domain.to_string()
    };

    let url = format!(
        "https://api.porkbun.com/api/json/v3/ssl/retrieve/{}",
        root_domain
    );

    let resp = client
        .post(url)
        .json(&PorkbunAuth {
            secretapikey: secret_api_key,
            apikey: api_key,
        })
        .send()
        .await?
        .error_for_status()?
        .json::<PorkbunSslRetrieveResponse>()
        .await?;

    if resp.status.to_ascii_uppercase() != "SUCCESS" {
        let msg = resp.message.clone().unwrap_or_default();
        return Err(format!("Porkbun SSL retrieve failed for {}: {}", domain, msg).into());
    }

    Ok(resp)
}

async fn porkbun_dns_retrieve(
    client: &Client,
    api_key: &str,
    secret_api_key: &str,
    zone: &str,
) -> Result<PorkbunDnsRetrieveResponse, DynError> {
    let url = format!(
        "https://api.porkbun.com/api/json/v3/dns/retrieve/{}",
        zone
    );

    let resp = client
        .post(url)
        .json(&PorkbunAuth {
            secretapikey: secret_api_key,
            apikey: api_key,
        })
        .send()
        .await?
        .error_for_status()?
        .json::<PorkbunDnsRetrieveResponse>()
        .await?;

    if resp.status.to_ascii_uppercase() != "SUCCESS" {
        let msg = resp.message.clone().unwrap_or_default();
        return Err(format!("Porkbun DNS retrieve failed for {}: {}", zone, msg).into());
    }

    Ok(resp)
}

async fn porkbun_dns_create(
    client: &Client,
    api_key: &str,
    secret_api_key: &str,
    zone: &str,
    subdomain: Option<&str>,
    ip: &str,
    ttl: Option<u32>,
) -> Result<(), DynError> {
    let url = format!("https://api.porkbun.com/api/json/v3/dns/create/{}", zone);

    let resp = client
        .post(url)
        .json(&PorkbunDnsCreateRequest {
            secretapikey: secret_api_key,
            apikey: api_key,
            name: subdomain,
            r#type: "A",
            content: ip,
            ttl,
        })
        .send()
        .await?
        .error_for_status()?
        .json::<PorkbunStatusResponse>()
        .await?;

    if resp.status.to_ascii_uppercase() != "SUCCESS" {
        let msg = resp.message.clone().unwrap_or_default();
        return Err(format!("Porkbun DNS create failed for {}: {}", zone, msg).into());
    }

    Ok(())
}

async fn porkbun_dns_edit_by_name_type(
    client: &Client,
    api_key: &str,
    secret_api_key: &str,
    zone: &str,
    record_type: &str,
    subdomain: Option<&str>,
    ip: &str,
    ttl: Option<u32>,
) -> Result<(), DynError> {
    let url = match subdomain {
        Some(name) => format!(
            "https://api.porkbun.com/api/json/v3/dns/editByNameType/{}/{}/{}",
            zone, record_type, name
        ),
        None => format!(
            "https://api.porkbun.com/api/json/v3/dns/editByNameType/{}/{}",
            zone, record_type
        ),
    };

    let resp = client
        .post(url)
        .json(&PorkbunDnsEditByNameTypeRequest {
            secretapikey: secret_api_key,
            apikey: api_key,
            content: ip,
            ttl,
        })
        .send()
        .await?
        .error_for_status()?
        .json::<PorkbunStatusResponse>()
        .await?;

    if resp.status.to_ascii_uppercase() != "SUCCESS" {
        let msg = resp.message.clone().unwrap_or_default();
        return Err(format!("Porkbun DNS edit failed for {}: {}", zone, msg).into());
    }

    Ok(())
}

async fn upsert_a_record(
    client: &Client,
    api_key: &str,
    secret_api_key: &str,
    zone: &str,
    subdomain: Option<&str>,
    ip: &str,
    ttl: Option<u32>,
) -> Result<(), DynError> {
    let existing = porkbun_dns_retrieve(client, api_key, secret_api_key, zone)
        .await?
        .records
        .unwrap_or_default();

    let target_name = match subdomain {
        Some(s) if !s.is_empty() => format!("{}.{}", s.trim_end_matches('.'), zone),
        _ => zone.to_string(),
    }
    .trim_end_matches('.')
    .to_ascii_lowercase();

    let has_record = existing.iter().any(|r| {
        r.r#type.eq_ignore_ascii_case("A")
            && r.name.trim_end_matches('.').eq_ignore_ascii_case(&target_name)
    });

    if has_record {
        porkbun_dns_edit_by_name_type(
            client,
            api_key,
            secret_api_key,
            zone,
            "A",
            subdomain,
            ip,
            ttl,
        )
        .await
    } else {
        porkbun_dns_create(
            client,
            api_key,
            secret_api_key,
            zone,
            subdomain,
            ip,
            ttl,
        )
        .await
    }
}

enum PorkbunSslTargetOrPath {
    Config(crate::config::PorkbunSslTarget),
    PathPair(PathBuf, PathBuf),
}

fn build_porkbun_ssl_targets_from_hosts(config: &Config) -> HashMap<String, PorkbunSslTargetOrPath> {
    let mut targets = HashMap::new();

    for (domain, host) in &config.hosts {
        if let Some(tls) = host.tls.as_ref() {
            if let (Some(cert), Some(key)) = (tls.cert_file.as_ref(), tls.key_file.as_ref()) {
                targets.insert(
                    domain.clone(),
                    PorkbunSslTargetOrPath::PathPair(PathBuf::from(cert), PathBuf::from(key)),
                );
            }
        }
    }

    targets
}
