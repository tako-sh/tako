//! Installer-issued host capability and the only operations available before admission.
use std::{io::Read, sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls::{
    ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    BootstrapResponse, DeviceId, DeviceName, KeyFingerprint, MAX_BOOTSTRAP_BYTES, NetworkId,
    RegistrySnapshot, RequestId, WgChallenge,
    api::{RuntimeError, RuntimeResult},
    invitation::InvitationToken,
};

pub const PATH: &str = "/v0/pairing";
pub const TOKEN_LIFETIME: u64 = 600;

#[derive(Clone)]
pub struct PairingToken {
    pub endpoint: String,
    pub pin: KeyFingerprint,
    pub token: InvitationToken,
}

impl PairingToken {
    pub fn encode(&self) -> RuntimeResult<Zeroizing<String>> {
        endpoint_url(&self.endpoint)?;
        // A single compact word for terminal selection. Fixed-width fields
        // avoid serializing hex and JSON field names into the copied material.
        let mut bytes = Zeroizing::new(Vec::with_capacity(64 + self.endpoint.len()));
        bytes.extend_from_slice(self.pin.as_bytes());
        bytes.extend_from_slice(self.token.secret_bytes()?.as_slice());
        bytes.extend_from_slice(self.endpoint.as_bytes());
        Ok(Zeroizing::new(format!(
            "tako-pair-0.{}",
            URL_SAFE_NO_PAD.encode(bytes.as_slice())
        )))
    }

    pub fn decode(value: &str) -> RuntimeResult<Self> {
        let invalid = || RuntimeError::Invalid("invalid server pairing token");
        if value.len() > 2048 {
            return Err(invalid());
        }
        let value = value
            .trim()
            .strip_prefix("tako-pair-0.")
            .ok_or_else(invalid)?;
        let bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(value).map_err(|_| invalid())?);
        let (pin, rest) = bytes.split_at_checked(32).ok_or_else(invalid)?;
        let (secret, endpoint) = rest.split_at_checked(32).ok_or_else(invalid)?;
        let endpoint = std::str::from_utf8(endpoint)
            .map_err(|_| invalid())?
            .to_owned();
        endpoint_url(&endpoint)?;
        Ok(Self {
            endpoint,
            pin: hex::encode(pin).parse()?,
            token: InvitationToken::from_bytes(secret.try_into().map_err(|_| invalid())?),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingRequest {
    pub resume: InvitationToken,
    pub action: PairingAction,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum PairingAction {
    Resume,
    Claim {
        token: InvitationToken,
        network: NetworkId,
        name: DeviceName,
        owner: DeviceId,
    },
    Answer {
        challenge: WgChallenge,
    },
    Begin {
        issuer: DeviceId,
        pending_id: RequestId,
    },
    Complete {
        issuer: DeviceId,
        pending_id: RequestId,
        challenge_id: RequestId,
        challenge: WgChallenge,
    },
    Install {
        snapshot: RegistrySnapshot,
        signature: String,
        attestation: Option<Attestation>,
    },
}

const ATTEST_NAMESPACE: &str = "tako-server-admission-attestation-v0";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attestation {
    pub issued_at: u64,
    pub signature: String,
}

pub fn binding(resume: &InvitationToken) -> RuntimeResult<KeyFingerprint> {
    Ok(resume.hash()?.parse()?)
}

fn attestation_bytes(
    device: &DeviceId,
    binding: &KeyFingerprint,
    snapshot: &RegistrySnapshot,
    issued_at: u64,
) -> RuntimeResult<Vec<u8>> {
    let digest = KeyFingerprint::of_bytes(&serde_json::to_vec(snapshot)?);
    Ok(serde_json::to_vec(&(device, binding, digest, issued_at))?)
}

pub fn attest(
    keys: &crate::LocalDeviceKeys,
    device: &DeviceId,
    binding: &KeyFingerprint,
    snapshot: &RegistrySnapshot,
    now: u64,
) -> RuntimeResult<Attestation> {
    let signature = keys.sign(
        ATTEST_NAMESPACE,
        &attestation_bytes(device, binding, snapshot, now)?,
    )?;
    Ok(Attestation {
        issued_at: now,
        signature,
    })
}

impl Attestation {
    pub fn verify(
        &self,
        issuer: &DeviceId,
        device: &DeviceId,
        binding: &KeyFingerprint,
        snapshot: &RegistrySnapshot,
        now: u64,
    ) -> RuntimeResult<()> {
        if now.saturating_sub(self.issued_at) > 300 || self.issued_at > now.saturating_add(120) {
            return Err(RuntimeError::Authentication);
        }
        let members = snapshot.effective_members(now)?;
        let member = members
            .get(issuer)
            .filter(|m| matches!(m.kind, crate::MemberKind::Server(_)) && m.permissions.is_full())
            .ok_or(RuntimeError::Denied)?;
        member.request.verify_signature(
            ATTEST_NAMESPACE,
            &attestation_bytes(device, binding, snapshot, self.issued_at)?,
            &self.signature,
        )?;
        Ok(())
    }
}

const INSTALL_NAMESPACE: &str = "tako-host-pairing-install-v0";

fn install_transcript(
    resume: &InvitationToken,
    snapshot: &RegistrySnapshot,
) -> RuntimeResult<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        resume.hash()?,
        KeyFingerprint::of_bytes(&serde_json::to_vec(snapshot)?),
    ))?)
}

pub fn sign_install(
    keys: &crate::LocalDeviceKeys,
    resume: &InvitationToken,
    snapshot: &RegistrySnapshot,
) -> RuntimeResult<String> {
    Ok(keys.sign(INSTALL_NAMESPACE, &install_transcript(resume, snapshot)?)?)
}

pub fn verify_install(
    owner: &DeviceId,
    resume: &InvitationToken,
    snapshot: &RegistrySnapshot,
    signature: &str,
    now: u64,
) -> RuntimeResult<()> {
    let members = snapshot.effective_members(now)?;
    let member = members
        .get(owner)
        .filter(|m| m.permissions.is_full())
        .ok_or(RuntimeError::Denied)?;
    member.request.verify_signature(
        INSTALL_NAMESPACE,
        &install_transcript(resume, snapshot)?,
        signature,
    )?;
    Ok(())
}

fn endpoint_url(endpoint: &str) -> RuntimeResult<reqwest::Url> {
    let invalid = || RuntimeError::Invalid("expected a pairing DNS name or IP address and port");
    if endpoint.len() > 260
        || !endpoint
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-:[]".contains(&c))
    {
        return Err(invalid());
    }
    let (host, port) = endpoint.rsplit_once(':').ok_or_else(invalid)?;
    if host.is_empty() || port.parse::<u16>().ok().is_none_or(|p| p == 0) {
        return Err(invalid());
    }
    reqwest::Url::parse(&format!("https://{endpoint}{PATH}")).map_err(|_| invalid())
}

// The host console supplies the exact leaf digest out of band. The address can
// be a NAT mapping or DNS alias. TLS CertificateVerify proves private-key possession.
#[derive(Debug)]
struct HostPin(KeyFingerprint);

impl ServerCertVerifier for HostPin {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if KeyFingerprint::of_bytes(leaf.as_ref()) != self.0 {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("pairing requires TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        if dss.scheme != SignatureScheme::ML_DSA_65 {
            return Err(rustls::Error::General("pairing requires ML-DSA-65".into()));
        }
        rustls::crypto::verify_tls13_signature(
            msg,
            cert,
            dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ML_DSA_65]
    }
}

fn connection(pin: &KeyFingerprint) -> RuntimeResult<reqwest::blocking::Client> {
    let mut tls = ClientConfig::builder_with_provider(crate::tls::provider()?.into())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| RuntimeError::Invalid("pairing TLS policy"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(HostPin(pin.clone())))
        .with_no_client_auth();
    tls.resumption = rustls::client::Resumption::disabled();
    tls.enable_early_data = false;
    reqwest::blocking::Client::builder()
        .use_preconfigured_tls(tls)
        .https_only(true)
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| RuntimeError::Invalid("could not create pairing TLS client"))
}

pub fn check_listener(endpoint: &str, pin: &KeyFingerprint) -> RuntimeResult<()> {
    let response = connection(pin)?
        .get(endpoint_url(endpoint)?)
        .timeout(Duration::from_secs(1))
        .send()
        .map_err(|_| RuntimeError::Invalid("pinned server pairing listener unavailable"))?;
    if response.status() != reqwest::StatusCode::NO_CONTENT {
        return Err(RuntimeError::Invalid("pairing listener is unavailable"));
    }
    Ok(())
}

pub fn exchange(
    endpoint: &str,
    pin: &KeyFingerprint,
    request: &PairingRequest,
) -> RuntimeResult<BootstrapResponse> {
    let bytes = serde_json::to_vec(request)?;
    if bytes.len() > MAX_BOOTSTRAP_BYTES {
        return Err(RuntimeError::Capacity("server pairing request"));
    }
    let response = connection(pin)?.post(endpoint_url(endpoint)?)
        .header("Content-Type", "application/json").body(bytes).send()
        .map_err(|error| {
            if error.is_connect() {
                RuntimeError::PairingRequestNotApplied("could not reach the pinned pairing endpoint; check the address, certificate pin, and TCP port")
            } else {
                RuntimeError::Invalid("could not confirm the response from the pinned pairing endpoint")
            }
        })?;
    if !response.status().is_success() {
        return Err(match response.status().as_u16() {
            403 => RuntimeError::PairingRequestNotApplied(
                "pairing credential expired, rotated, or claimed by another workstation",
            ),
            409 => RuntimeError::Conflict("another enrollment or installer is in progress"),
            _ => RuntimeError::Invalid(
                "server refused the pairing exchange; check enrollment and host configuration",
            ),
        });
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_BOOTSTRAP_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BOOTSTRAP_BYTES {
        return Err(RuntimeError::Capacity("server pairing response"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| RuntimeError::Invalid("invalid server pairing response"))
}
