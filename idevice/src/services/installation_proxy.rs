//! iOS Installation Proxy Service Client
//!
//! Provides functionality for interacting with the installation_proxy service on iOS devices,
//! which allows querying and managing installed applications.

use std::{collections::HashMap, time::Duration};

use plist::Dictionary;
use tracing::warn;

use crate::{Idevice, IdeviceError, IdeviceService, obf, time::timeout};

// Native deadlines deliberately expire before the Swift caller's 300s watchdog.
const INSTALL_DEADLINES: InstallDeadlines = InstallDeadlines {
    command: Duration::from_secs(20),
    response: Duration::from_secs(60),
    total: Duration::from_secs(240),
};

#[derive(Clone, Copy)]
struct InstallDeadlines {
    command: Duration,
    response: Duration,
    total: Duration,
}

fn unknown_outcome(reason: impl Into<String>) -> IdeviceError {
    InstallationProxyError::InstallOutcomeUnknown(reason.into()).into()
}

/// Errors specific to installation proxy operations
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum InstallationProxyError {
    #[error("installation proxy operation failed: {0}")]
    OperationFailed(String),
    #[error("malformed package archive: {0}")]
    MalformedPackageArchive(#[from] async_zip::error::ZipError),
    #[error("installation outcome unknown: {0}; check installed state before retrying")]
    InstallOutcomeUnknown(String),
}

impl InstallationProxyError {
    pub fn sub_code(&self) -> i32 {
        match self {
            Self::OperationFailed(_) => 1,
            Self::MalformedPackageArchive(_) => 2,
            Self::InstallOutcomeUnknown(_) => 3,
        }
    }
}

/// Client for interacting with the iOS installation proxy service
///
/// This service provides access to information about installed applications
/// and can perform application management operations.
#[derive(Debug)]
pub struct InstallationProxyClient {
    /// The underlying device connection with established installation_proxy service
    pub idevice: Idevice,
}

impl IdeviceService for InstallationProxyClient {
    /// Returns the installation proxy service name as registered with lockdownd
    fn service_name() -> std::borrow::Cow<'static, str> {
        obf!("com.apple.mobile.installation_proxy")
    }

    async fn from_stream(idevice: Idevice) -> Result<Self, crate::IdeviceError> {
        Ok(Self::new(idevice))
    }
}

impl InstallationProxyClient {
    /// Creates a new installation proxy client from an existing device connection
    ///
    /// # Arguments
    /// * `idevice` - Pre-established device connection
    pub fn new(idevice: Idevice) -> Self {
        Self { idevice }
    }

    /// Retrieves information about installed applications
    ///
    /// # Arguments
    /// * `application_type` - Optional filter for application type:
    ///   - "System" for system applications
    ///   - "User" for user-installed applications
    ///   - "Any" for all applications (default)
    /// * `bundle_identifiers` - Optional list of specific bundle IDs to query
    ///
    /// # Returns
    /// A HashMap mapping bundle identifiers to application information plist values
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The response is malformed
    /// - The service returns an error
    ///
    /// # Example
    /// ```rust
    /// let apps = client.get_apps(Some("User".to_string()), None).await?;
    /// for (bundle_id, info) in apps {
    ///     println!("{}: {:?}", bundle_id, info);
    /// }
    /// ```
    pub async fn get_apps(
        &mut self,
        application_type: Option<&str>,
        bundle_identifiers: Option<Vec<String>>,
    ) -> Result<HashMap<String, plist::Value>, IdeviceError> {
        let application_type = application_type.unwrap_or("Any");

        let req = crate::plist!({
            "Command": "Lookup",
            "ClientOptions": {
                "ApplicationType": application_type,
                "BundleIDs":? bundle_identifiers,
            }
        });
        self.idevice.send_plist(req).await?;

        let mut res = self.idevice.read_plist().await?;
        match res.remove("LookupResult") {
            Some(plist::Value::Dictionary(res)) => {
                Ok(res.into_iter().collect::<HashMap<String, plist::Value>>())
            }
            _ => Err(IdeviceError::UnexpectedResponse(
                "missing LookupResult dictionary in response".into(),
            )),
        }
    }

    /// Installs an application package on the device
    ///
    /// # Arguments
    /// * `package_path` - Path to the .ipa package in the AFC jail (device's installation directory)
    /// * `options` - Optional installation options as a plist dictionary
    ///
    /// # Returns
    /// `Ok(())` on successful installation
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The installation fails
    /// - The service returns an error
    ///
    /// # Note
    /// The package_path should be relative to the AFC jail root
    pub async fn install(
        &mut self,
        package_path: impl Into<String>,
        options: Option<plist::Value>,
    ) -> Result<(), IdeviceError> {
        self.install_with_callback(package_path, options, |_| async {}, ())
            .await
    }

    /// Installs an application package on the device
    ///
    /// # Arguments
    /// * `package_path` - Path to the .ipa package in the AFC jail (device's installation directory)
    /// * `options` - Optional installation options as a plist dictionary
    /// * `callback` - Progress callback that receives (percent_complete, state)
    /// * `state` - State to pass to the callback
    ///
    /// # Returns
    /// `Ok(())` on successful installation
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The installation fails
    /// - The service returns an error
    ///
    /// # Note
    /// The package_path should be relative to the AFC jail root
    pub async fn install_with_callback<Fut, S>(
        &mut self,
        package_path: impl Into<String>,
        options: Option<plist::Value>,
        callback: impl Fn((u64, S)) -> Fut,
        state: S,
    ) -> Result<(), IdeviceError>
    where
        Fut: std::future::Future<Output = ()>,
        S: Clone,
    {
        self.install_with_deadlines(
            package_path.into(),
            options,
            callback,
            state,
            INSTALL_DEADLINES,
        )
        .await
    }

    async fn install_with_deadlines<Fut, S>(
        &mut self,
        package_path: String,
        options: Option<plist::Value>,
        callback: impl Fn((u64, S)) -> Fut,
        state: S,
        deadlines: InstallDeadlines,
    ) -> Result<(), IdeviceError>
    where
        Fut: std::future::Future<Output = ()>,
        S: Clone,
    {
        let options = options.unwrap_or(plist::Value::Dictionary(Dictionary::new()));
        let command = crate::plist!({
            "Command": "Install",
            "ClientOptions": options,
            "PackagePath": package_path,
        });

        let result = timeout(deadlines.total, async {
            tracing::info!("installation proxy: writing install request");
            timeout(deadlines.command, self.idevice.send_plist(command))
                .await
                .map_err(|_| unknown_outcome("install request write deadline exceeded"))?
                .map_err(|e| unknown_outcome(format!("install request write failed: {e}")))?;
            tracing::info!("installation proxy: install request written; awaiting status");

            loop {
                // read_exact is not cancellation-safe. If a timeout or transport
                // failure occurs, discard the entire stream instead of resuming
                // a partially consumed length-prefixed plist.
                let value = timeout(deadlines.response, self.idevice.read_plist_value())
                    .await
                    .map_err(|_| {
                        unknown_outcome(
                            "no complete installation status response before inactivity deadline",
                        )
                    })?
                    .map_err(|e| {
                        unknown_outcome(format!("installation status read failed: {e}"))
                    })?;
                let response = value
                    .as_dictionary()
                    .ok_or_else(|| unknown_outcome("installation status was not a dictionary"))?;
                if let Some(error) = response.get("Error") {
                    let description = response
                        .get("ErrorDescription")
                        .and_then(|v| v.as_string())
                        .or_else(|| response.get("ErrorString").and_then(|v| v.as_string()))
                        .or_else(|| error.as_string())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{error:?}"));
                    return Err(InstallationProxyError::OperationFailed(description).into());
                }
                if let Some(description) =
                    response.get("ErrorDescription").and_then(|v| v.as_string())
                {
                    return Err(
                        InstallationProxyError::OperationFailed(description.to_owned()).into(),
                    );
                }
                let status = response.get("Status").and_then(|v| v.as_string());
                let percent = response
                    .get("PercentComplete")
                    .and_then(|v| v.as_unsigned_integer());
                // Do not log arbitrary status plist contents or paths.
                tracing::info!(
                    complete = status == Some("Complete"),
                    ?percent,
                    "installation proxy: status received"
                );
                if let Some(percent) = percent {
                    callback((percent, state.clone())).await;
                }
                if status == Some("Complete") {
                    return Ok(());
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err(unknown_outcome("overall installation deadline exceeded")));

        if result.is_err() {
            // The client must not be used again after a failed/ambiguous install.
            // Dropping this service stream does not cancel an install on iOS.
            drop(self.idevice.socket.take());
            tracing::warn!("installation proxy: failed; service stream discarded");
        }
        result
    }

    /// Upgrades an existing application on the device
    ///
    /// # Arguments
    /// * `package_path` - Path to the .ipa package in the AFC jail (device's installation directory)
    /// * `options` - Optional upgrade options as a plist dictionary
    ///
    /// # Returns
    /// `Ok(())` on successful upgrade
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The upgrade fails
    /// - The service returns an error
    pub async fn upgrade(
        &mut self,
        package_path: impl Into<String>,
        options: Option<plist::Value>,
    ) -> Result<(), IdeviceError> {
        self.upgrade_with_callback(package_path, options, |_| async {}, ())
            .await
    }

    /// Upgrades an existing application on the device
    ///
    /// # Arguments
    /// * `package_path` - Path to the .ipa package in the AFC jail (device's installation directory)
    /// * `options` - Optional upgrade options as a plist dictionary
    /// * `callback` - Progress callback that receives (percent_complete, state)
    /// * `state` - State to pass to the callback
    ///
    /// # Returns
    /// `Ok(())` on successful upgrade
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The upgrade fails
    /// - The service returns an error
    pub async fn upgrade_with_callback<Fut, S>(
        &mut self,
        package_path: impl Into<String>,
        options: Option<plist::Value>,
        callback: impl Fn((u64, S)) -> Fut,
        state: S,
    ) -> Result<(), IdeviceError>
    where
        Fut: std::future::Future<Output = ()>,
        S: Clone,
    {
        let package_path = package_path.into();
        let options = options.unwrap_or(plist::Value::Dictionary(Dictionary::new()));

        let command = crate::plist!({
            "Command": "Upgrade",
            "ClientOptions": options,
            "PackagePath": package_path,
        });

        self.idevice.send_plist(command).await?;

        self.watch_completion(callback, state).await
    }

    /// Uninstalls an application from the device
    ///
    /// # Arguments
    /// * `bundle_id` - Bundle identifier of the application to uninstall
    /// * `options` - Optional uninstall options as a plist dictionary
    ///
    /// # Returns
    /// `Ok(())` on successful uninstallation
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The uninstallation fails
    /// - The service returns an error
    pub async fn uninstall(
        &mut self,
        bundle_id: impl Into<String>,
        options: Option<plist::Value>,
    ) -> Result<(), IdeviceError> {
        self.uninstall_with_callback(bundle_id, options, |_| async {}, ())
            .await
    }

    /// Uninstalls an application from the device
    ///
    /// # Arguments
    /// * `bundle_id` - Bundle identifier of the application to uninstall
    /// * `options` - Optional uninstall options as a plist dictionary
    /// * `callback` - Progress callback that receives (percent_complete, state)
    /// * `state` - State to pass to the callback
    ///
    /// # Returns
    /// `Ok(())` on successful uninstallation
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The uninstallation fails
    /// - The service returns an error
    pub async fn uninstall_with_callback<Fut, S>(
        &mut self,
        bundle_id: impl Into<String>,
        options: Option<plist::Value>,
        callback: impl Fn((u64, S)) -> Fut,
        state: S,
    ) -> Result<(), IdeviceError>
    where
        Fut: std::future::Future<Output = ()>,
        S: Clone,
    {
        let bundle_id = bundle_id.into();
        let options = options.unwrap_or(plist::Value::Dictionary(Dictionary::new()));

        let command = crate::plist!({
            "Command": "Uninstall",
            "ApplicationIdentifier": bundle_id,
            "ClientOptions": options,
        });

        self.idevice.send_plist(command).await?;

        self.watch_completion(callback, state).await
    }

    /// Checks if the device capabilities match the required capabilities
    ///
    /// # Arguments
    /// * `capabilities` - List of required capabilities as plist values
    /// * `options` - Optional check options as a plist dictionary
    ///
    /// # Returns
    /// `true` if all capabilities are supported, `false` otherwise
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The service returns an error
    pub async fn check_capabilities_match(
        &mut self,
        capabilities: Vec<plist::Value>,
        options: Option<plist::Value>,
    ) -> Result<bool, IdeviceError> {
        let options = options.unwrap_or(plist::Value::Dictionary(Dictionary::new()));

        let command = crate::plist!({
            "Command": "CheckCapabilitiesMatch",
            "ClientOptions": options,
            "Capabilities": capabilities
        });

        self.idevice.send_plist(command).await?;
        let mut res = self.idevice.read_plist().await?;

        if let Some(caps) = res.remove("LookupResult").and_then(|x| x.as_boolean()) {
            Ok(caps)
        } else {
            Err(IdeviceError::UnexpectedResponse(
                "missing LookupResult boolean in CheckCapabilitiesMatch response".into(),
            ))
        }
    }

    /// Browses installed applications on the device
    ///
    /// # Arguments
    /// * `options` - Optional browse options as a plist dictionary
    ///
    /// # Returns
    /// A vector of plist values representing application information
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The service returns an error
    ///
    /// # Note
    /// This method streams application information in chunks and collects them into a single vector
    pub async fn browse(
        &mut self,
        options: Option<plist::Value>,
    ) -> Result<Vec<plist::Value>, IdeviceError> {
        let options = options.unwrap_or(plist::Value::Dictionary(Dictionary::new()));

        let command = crate::plist!({
            "Command": "Browse",
            "ClientOptions": options,
        });

        self.idevice.send_plist(command).await?;

        let mut values = Vec::new();
        loop {
            let mut res = self.idevice.read_plist().await?;

            if let Some(list) = res.remove("CurrentList").and_then(|x| x.into_array()) {
                for v in list.into_iter() {
                    values.push(v);
                }
            } else {
                warn!("browse didn't contain current list");
                break;
            }

            if let Some(status) = res.get("Status").and_then(|x| x.as_string())
                && status == "Complete"
            {
                break;
            }
        }
        Ok(values)
    }

    /// Watches for operation completion and handles progress callbacks
    ///
    /// # Arguments
    /// * `callback` - Optional progress callback that receives (percent_complete, state)
    /// * `state` - Optional state to pass to the callback
    ///
    /// # Returns
    /// `Ok(())` when the operation completes successfully
    ///
    /// # Errors
    /// Returns `IdeviceError` if:
    /// - Communication fails
    /// - The operation fails
    /// - The service returns an error
    async fn watch_completion<Fut, S>(
        &mut self,
        callback: impl Fn((u64, S)) -> Fut,
        state: S,
    ) -> Result<(), IdeviceError>
    where
        Fut: std::future::Future<Output = ()>,
        S: Clone,
    {
        loop {
            let mut res = self.idevice.read_plist().await?;

            if let Some(e) = res.remove("ErrorDescription").and_then(|x| x.into_string()) {
                return Err(InstallationProxyError::OperationFailed(e.to_string()).into());
            }

            if let Some(c) = res
                .remove("PercentComplete")
                .and_then(|x| x.as_unsigned_integer())
            {
                callback((c, state.clone())).await;
            }

            if let Some(c) = res.remove("Status").and_then(|x| x.into_string())
                && c == "Complete"
            {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "rsd")]
impl crate::RsdService for InstallationProxyClient {
    fn rsd_service_name() -> std::borrow::Cow<'static, str> {
        crate::obf!("com.apple.mobile.installation_proxy.shim.remote")
    }
    async fn from_stream(stream: Box<dyn crate::ReadWrite>) -> Result<Self, crate::IdeviceError> {
        let mut idevice = crate::Idevice::new(stream, "");
        idevice.rsd_checkin().await?;
        Ok(Self::new(idevice))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod install_deadline_tests {
    use super::*;
    use tokio::io::duplex;

    fn limits() -> InstallDeadlines {
        InstallDeadlines {
            command: Duration::from_millis(100),
            response: Duration::from_millis(100),
            total: Duration::from_millis(350),
        }
    }

    fn pair(capacity: usize) -> (InstallationProxyClient, Idevice) {
        let (client, server) = duplex(capacity);
        (
            InstallationProxyClient::new(Idevice::new(Box::new(client), "")),
            Idevice::new(Box::new(server), ""),
        )
    }

    async fn install(client: &mut InstallationProxyClient) -> Result<(), IdeviceError> {
        client
            .install_with_deadlines("fixture.ipa".into(), None, |_| async {}, (), limits())
            .await
    }

    fn assert_unknown(
        result: Result<(), IdeviceError>,
        client: &InstallationProxyClient,
        stage: &str,
    ) {
        let error = result.unwrap_err();
        assert!(
            matches!(
                error,
                IdeviceError::InstallationProxy(InstallationProxyError::InstallOutcomeUnknown(_))
            ),
            "{error}"
        );
        assert!(error.to_string().contains(stage), "{error}");
        assert!(client.idevice.socket.is_none());
    }

    #[tokio::test]
    async fn complete_and_progress() {
        let (mut client, mut server) = pair(8192);
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let peer = async {
            let req = server.read_plist().await.unwrap();
            assert_eq!(
                req.get("Command").and_then(|v| v.as_string()),
                Some("Install")
            );
            server
                .send_plist(crate::plist!({"Status":"Installing", "PercentComplete":42}))
                .await
                .unwrap();
            server
                .send_plist(crate::plist!({"Status":"Complete", "PercentComplete":100}))
                .await
                .unwrap();
        };
        let (result, _) = tokio::join!(
            client.install_with_deadlines(
                "fixture.ipa".into(),
                None,
                |(p, state): (u64, std::sync::Arc<std::sync::Mutex<Vec<u64>>>)| async move {
                    state.lock().unwrap().push(p);
                },
                received.clone(),
                limits()
            ),
            peer
        );
        result.unwrap();
        assert_eq!(*received.lock().unwrap(), vec![42, 100]);
    }

    #[tokio::test]
    async fn blocked_command_write_discards_stream() {
        let (mut client, _server) = pair(1);
        let result = install(&mut client).await;
        assert_unknown(result, &client, "write deadline");
    }

    #[tokio::test]
    async fn no_first_status_discards_stream() {
        let (mut client, mut server) = pair(8192);
        let (result, _) = tokio::join!(install(&mut client), async {
            server.read_plist().await.unwrap();
            tokio::time::sleep(Duration::from_millis(180)).await;
        });
        assert_unknown(result, &client, "inactivity deadline");
    }

    #[tokio::test]
    async fn status_then_silence_discards_stream() {
        let (mut client, mut server) = pair(8192);
        let (result, _) = tokio::join!(install(&mut client), async {
            server.read_plist().await.unwrap();
            server
                .send_plist(crate::plist!({"Status":"Installing", "PercentComplete":42}))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(180)).await;
        });
        assert_unknown(result, &client, "inactivity deadline");
    }

    #[tokio::test]
    async fn continuous_nonterminal_status_cannot_extend_total_deadline() {
        let (mut client, mut server) = pair(8192);
        let (result, _) = tokio::join!(install(&mut client), async {
            server.read_plist().await.unwrap();
            for _ in 0..15 {
                if server
                    .send_plist(crate::plist!({"Status":"Installing", "PercentComplete":42}))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        });
        assert_unknown(result, &client, "overall installation deadline");
    }

    #[tokio::test]
    async fn explicit_device_failure_is_not_an_unknown_outcome() {
        let (mut client, mut server) = pair(8192);
        let (result, _) = tokio::join!(install(&mut client), async {
            server.read_plist().await.unwrap();
            server.send_plist(crate::plist!({"Error":"FixtureError", "ErrorDescription":"synthetic rejection"})).await.unwrap();
        });
        assert!(matches!(
            result,
            Err(IdeviceError::InstallationProxy(
                InstallationProxyError::OperationFailed(_)
            ))
        ));
        assert!(client.idevice.socket.is_none());
    }

    #[tokio::test]
    async fn partial_response_is_not_reused() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = pair(8192);
        let (result, _) = tokio::join!(install(&mut client), async {
            server.read_plist().await.unwrap();
            let socket = server.socket.as_mut().unwrap();
            socket.write_all(&100u32.to_be_bytes()).await.unwrap();
            socket.write_all(b"partial").await.unwrap();
            tokio::time::sleep(Duration::from_millis(180)).await;
        });
        assert_unknown(result, &client, "inactivity deadline");
    }
}
