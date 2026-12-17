// Copyright 2022 the homieflow authors.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.

use axum_server::tls_rustls::RustlsConfig;
use homie_controller::HomieController;
use homieflow::config::Config as _;
use homieflow::config::Error as ConfigError;
use homieflow::config::server::Config;
use homieflow::homegraph::HomeGraphClient;
use homieflow::homie::get_mqtt_options;
use homieflow::homie::spawn_homie_poller;
use jsonwebtoken::crypto::CryptoProvider;
use jsonwebtoken::crypto::aws_lc::DEFAULT_PROVIDER;
use rustls::ClientConfig;
use rustls::RootCertStore;
use rustls::crypto::aws_lc_rs::default_provider;
use std::collections::HashMap;
use std::env;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::select;
use tracing::{debug, error, info};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    const HIDE_TIMESTAMP_ENV: &str = "HOMIEFLOW_HIDE_TIMESTAMP";

    homieflow::config::init_logging(env::var_os(HIDE_TIMESTAMP_ENV).is_some());
    let config_path = env::var("HOMIEFLOW_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| Config::default_path());

    debug!("Config path: {:?}", config_path);

    let config = match Config::read(&config_path) {
        Ok(config) => config,
        Err(ConfigError::IO(err)) => match err.kind() {
            io::ErrorKind::NotFound => {
                error!("Config file could not be found at {:?}", config_path);
                return Ok(());
            }
            _ => panic!("Read config IO Error: {}", err),
        },
        Err(err) => panic!("Config error: {}", err),
    };
    debug!("Config: {:#?}", config);

    CryptoProvider::install_default(&DEFAULT_PROVIDER)
        .expect("Failed to install default crypto provider for jsonwebtoken");

    default_provider()
        .install_default()
        .expect("Failed to install default crypto provider");

    let home_graph_client;
    let request_sync_rate_limit;
    if let Some(google) = &config.google {
        home_graph_client = Some(HomeGraphClient::connect(&google.credentials_file).await?);
        request_sync_rate_limit = Duration::from_secs(google.request_sync_rate_limit_seconds);
    } else {
        home_graph_client = None;
        // This value doesn't really matter, so just use a high number to avoid wasting time.
        request_sync_rate_limit = Duration::from_secs(1000);
    }
    let mut homie_controllers = HashMap::new();
    let mut join_handles = Vec::new();
    let tls_client_config = get_tls_client_config();
    for user in &config.users {
        if let Some(homie_config) = &user.homie {
            let mqtt_options = get_mqtt_options(
                homie_config,
                if homie_config.use_tls {
                    Some(tls_client_config.clone())
                } else {
                    None
                },
            );
            let (controller, event_loop) =
                HomieController::new(mqtt_options, &homie_config.homie_prefix);
            let controller = Arc::new(controller);

            let handle = spawn_homie_poller(
                controller.clone(),
                event_loop,
                home_graph_client.clone(),
                user.id,
                homie_config.reconnect_interval,
                request_sync_rate_limit,
            );
            join_handles.push(handle);
            homie_controllers.insert(user.id, controller);
        }
    }

    let state = homieflow::State {
        config: Arc::new(config),
        homie_controllers: Arc::new(homie_controllers),
    };

    let address = SocketAddr::new(state.config.network.address, state.config.network.port);

    let fut = axum_server::bind(address).serve(homieflow::app(state.clone()).into_make_service());
    info!("Starting server at {}", address);
    if let Some(tls) = &state.config.tls {
        let tls_address = SocketAddr::new(tls.address, tls.port);
        let tls_config = RustlsConfig::from_pem_file(&tls.certificate, &tls.private_key).await?;
        let tls_fut = axum_server::bind_rustls(tls_address, tls_config)
            .serve(homieflow::app(state).into_make_service());
        info!("Starting TLS server at {}", tls_address);

        select! {
            val = fut => val?,
            val = tls_fut => val?
        };
    } else {
        fut.await?;
    }

    Ok(())
}

fn get_tls_client_config() -> Arc<ClientConfig> {
    let mut root_store = RootCertStore::empty();
    root_store.add_parsable_certificates(
        rustls_native_certs::load_native_certs().expect("Failed to load platform certificates."),
    );
    let client_config = ClientConfig::builder_with_provider(
        rustls::crypto::CryptoProvider::get_default()
            .expect("Default CryptoProvider missing")
            .clone(),
    )
    .with_safe_default_protocol_versions()
    .expect("Error configuring TLS protocol versions")
    .with_root_certificates(root_store)
    .with_no_client_auth();
    Arc::new(client_config)
}
