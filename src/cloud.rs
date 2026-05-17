use std::{collections::HashMap, error::Error, io, path::Path};

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::{
    fs as tokio_fs,
    sync::watch,
    time::{sleep, Duration},
};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};

use crate::config::{Config, Host, SharedConfig, TlsReloadSignal};

type DynError = Box<dyn Error + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManagedCertificate {
    pub cert_file: String,
    pub key_file: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    pub cert_pem: String,
    pub key_pem: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManagedGatewayConfig {
    #[serde(default)]
    pub ssl: Option<bool>,
    #[serde(default)]
    pub ssl_cert_file: Option<String>,
    #[serde(default)]
    pub ssl_key_file: Option<String>,
    #[serde(default)]
    pub hosts: HashMap<String, Host>,
    #[serde(default)]
    pub certificates: HashMap<String, ManagedCertificate>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum ClientMessage {
    #[serde(rename = "auth")]
    Auth {
        token: String,
        customer_id: String,
        bootstrap: ManagedGatewayConfig,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ServerMessage {
    #[serde(rename = "sync")]
    Sync { config: ManagedGatewayConfig },
    #[serde(rename = "error")]
    Error { message: String },
}

pub fn spawn_cloud_management_task(
    shared_config: SharedConfig,
    tls_reload_tx: watch::Sender<TlsReloadSignal>,
) {
    tokio::spawn(async move {
        loop {
            let (enabled, reconnect_seconds) = {
                let guard = shared_config.read().await;
                (guard.cloud_enabled(), guard.cloud_reconnect_interval_seconds())
            };

            if !enabled {
                sleep(Duration::from_secs(5)).await;
                continue;
            }

            println!(
                "Cloud management loop started, next reconnect interval: {}s",
                reconnect_seconds
            );

            if let Err(err) =
                run_cloud_session(shared_config.clone(), tls_reload_tx.clone()).await
            {
                eprintln!("Cloud management connection failed: {}", err);
            }

            println!(
                "Cloud management will retry connection in {}s",
                reconnect_seconds
            );
            sleep(Duration::from_secs(reconnect_seconds)).await;
        }
    });
}

async fn run_cloud_session(
    shared_config: SharedConfig,
    tls_reload_tx: watch::Sender<TlsReloadSignal>,
) -> Result<(), DynError> {
    let (wss_url, token, customer_id, bootstrap) = {
        let snapshot = shared_config.read().await.clone();
        let cloud = snapshot
            .cloud
            .as_ref()
            .ok_or_else(|| io_error("Cloud config is missing"))?;
        let wss_url = cloud
            .wss_url
            .clone()
            .ok_or_else(|| io_error("cloud.wss_url is missing"))?;
        let token = cloud
            .token
            .clone()
            .ok_or_else(|| io_error("cloud.token is missing"))?;
        let customer_id = cloud
            .customer_id
            .clone()
            .ok_or_else(|| io_error("cloud.customer_id is missing"))?;

        (wss_url, token, customer_id, build_bootstrap_config(&snapshot).await)
    };

    println!(
        "Connecting to cloud websocket: {} for customer: {}",
        wss_url, customer_id
    );
    println!(
        "Bootstrap summary before auth: hosts={}, certificates={}, ssl_enabled={}",
        bootstrap.hosts.len(),
        bootstrap.certificates.len(),
        bootstrap.ssl.unwrap_or(false)
    );

    let (mut ws_stream, _) = connect_async(wss_url.as_str()).await?;
    println!("Cloud websocket connected: {}", wss_url);
    let auth_message = ClientMessage::Auth {
        token,
        customer_id,
        bootstrap,
    };
    ws_stream
        .send(Message::Text(serde_json::to_string(&auth_message)?))
        .await?;
    println!("Cloud auth message sent successfully");

    while let Some(message) = ws_stream.next().await {
        match message? {
            Message::Text(text) => match serde_json::from_str::<ServerMessage>(&text)? {
                ServerMessage::Sync { config } => {
                    println!(
                        "Received cloud sync payload: hosts={}, certificates={}, ssl_enabled={}",
                        config.hosts.len(),
                        config.certificates.len(),
                        config.ssl.unwrap_or(false)
                    );
                    apply_managed_config(config, shared_config.clone(), tls_reload_tx.clone()).await?;
                }
                ServerMessage::Error { message } => {
                    eprintln!("Cloud server returned error: {}", message);
                    return Err(io_error(message));
                }
            },
            Message::Ping(payload) => {
                println!("Received cloud websocket ping, replying with pong");
                ws_stream.send(Message::Pong(payload)).await?;
            }
            Message::Close(frame) => {
                let reason = frame
                    .map(|item| item.reason.to_string())
                    .unwrap_or_else(|| "server closed websocket".to_string());
                eprintln!("Cloud websocket closed by server: {}", reason);
                return Err(io_error(reason));
            }
            Message::Pong(_) => {
                println!("Received cloud websocket pong");
            }
            other => {
                println!("Ignored cloud websocket frame: {:?}", other);
            }
        }
    }

    Err(io_error("cloud websocket disconnected"))
}

async fn build_bootstrap_config(config: &Config) -> ManagedGatewayConfig {
    let mut certificates = HashMap::new();

    if let (Some(cert_file), Some(key_file)) = (
        config.ssl_cert_file.clone(),
        config.ssl_key_file.clone(),
    ) {
        if let Some(certificate) = read_managed_certificate(&cert_file, &key_file).await {
            certificates.insert("default".to_string(), certificate);
        }
    }

    for (domain, host) in &config.hosts {
        let Some(tls) = host.tls.as_ref() else {
            continue;
        };
        let (Some(cert_file), Some(key_file)) = (tls.cert_file.as_ref(), tls.key_file.as_ref()) else {
            continue;
        };
        if let Some(certificate) = read_managed_certificate(cert_file, key_file).await {
            certificates.insert(domain.clone(), certificate);
        }
    }

    println!(
        "Prepared bootstrap config: hosts={}, certificates={}, ssl_enabled={}",
        config.hosts.len(),
        certificates.len(),
        config.ssl.unwrap_or(false)
    );

    ManagedGatewayConfig {
        ssl: config.ssl,
        ssl_cert_file: config.ssl_cert_file.clone(),
        ssl_key_file: config.ssl_key_file.clone(),
        hosts: config.hosts.clone(),
        certificates,
    }
}

async fn read_managed_certificate(cert_file: &str, key_file: &str) -> Option<ManagedCertificate> {
    let cert_pem = tokio_fs::read_to_string(cert_file).await.ok()?;
    let key_pem = tokio_fs::read_to_string(key_file).await.ok()?;

    Some(ManagedCertificate {
        cert_file: cert_file.to_string(),
        key_file: key_file.to_string(),
        expires_at: None,
        cert_pem,
        key_pem,
    })
}

async fn apply_managed_config(
    managed_config: ManagedGatewayConfig,
    shared_config: SharedConfig,
    tls_reload_tx: watch::Sender<TlsReloadSignal>,
) -> Result<(), DynError> {
    println!(
        "Applying managed config: hosts={}, certificates={}, ssl_enabled={}",
        managed_config.hosts.len(),
        managed_config.certificates.len(),
        managed_config.ssl.unwrap_or(false)
    );
    for certificate in managed_config.certificates.values() {
        write_certificate_file(&certificate.cert_file, &certificate.cert_pem).await?;
        write_certificate_file(&certificate.key_file, &certificate.key_pem).await?;
    }

    let ManagedGatewayConfig {
        ssl,
        ssl_cert_file,
        ssl_key_file,
        hosts,
        certificates: _,
    } = managed_config;

    let next_config = {
        let current = shared_config.read().await;
        let mut next = current.clone();
        next.hosts = hosts;
        if let Some(ssl) = ssl {
            next.ssl = Some(ssl);
        }
        if ssl_cert_file.is_some() {
            next.ssl_cert_file = ssl_cert_file;
        }
        if ssl_key_file.is_some() {
            next.ssl_key_file = ssl_key_file;
        }
        next
    };

    {
        let mut guard = shared_config.write().await;
        *guard = next_config;
    }

    let _ = tls_reload_tx.send(TlsReloadSignal::ConfigChanged);
    println!("Cloud managed configuration applied");

    Ok(())
}

async fn write_certificate_file(path: &str, content: &str) -> Result<(), DynError> {
    if let Some(parent) = Path::new(path).parent() {
        tokio_fs::create_dir_all(parent).await?;
    }
    tokio_fs::write(path, content).await?;
    println!(
        "Managed certificate file updated: {} ({} bytes)",
        path,
        content.len()
    );
    Ok(())
}

fn io_error(message: impl Into<String>) -> DynError {
    Box::new(io::Error::new(io::ErrorKind::Other, message.into()))
}
