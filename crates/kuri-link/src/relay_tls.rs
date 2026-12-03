//! Relay certificates on a Fuchsia device whose clock is not set yet.
//!
//! Fuchsia keeps its UTC clock stopped at a backstop, the time its system
//! image was built, until it learns the time from the network. On a board
//! with no battery for its real-time clock, and timekeeper's default of a
//! first network sample a day after boot, that is a day without the time.
//! Meanwhile every relay's certificate looks issued in the future, and iroh
//! reaches no relay: not to carry a connection, not to probe the network.
//!
//! So while the system says its clock has not started, a relay's chain is
//! checked as of the latest `notBefore` that stood in the way, not as of the
//! clock. The rest is checked as always: the chain to a trusted root, the
//! signatures, the name. What is given up is the check that the certificate
//! has not expired since: a certificate issued after the clock's reading is
//! accepted even if it has expired by now, which the device cannot tell. Once
//! the clock starts, the next handshake checks against it again.
//!
//! A device whose clock is set never takes this path. Connections between
//! peers do not depend on it either: iroh authenticates them by key, without
//! certificate dates.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};

/// The certificate check for relays on Fuchsia: iroh's own, from its
/// embedded roots, with the allowance above.
#[cfg(target_os = "fuchsia")]
pub(crate) fn ca_tls_config() -> iroh::tls::CaTlsConfig {
    use iroh::tls::CaTlsConfig;
    CaTlsConfig::custom_server_cert_verifier(Arc::new(|provider| {
        let inner = CaTlsConfig::embedded().server_cert_verifier(provider)?;
        Ok(Arc::new(UnsetClockVerifier::new(inner, utc_clock_started)))
    }))
}

/// Whether Fuchsia's UTC clock has started, that is, whether the system has
/// set the time. A clock that is missing, or that cannot be asked, counts as
/// started: nothing is relaxed on a guess.
#[cfg(target_os = "fuchsia")]
fn utc_clock_started() -> bool {
    // zircon/types.h, errors.h and time.h.
    const ZX_HANDLE_INVALID: u32 = 0;
    const ZX_CLOCK_STARTED: u32 = 1 << 4;
    const ZX_ERR_TIMED_OUT: i32 = -21;
    const ZX_TIME_INFINITE_PAST: i64 = i64::MIN;
    extern "C" {
        // From libc: the process's UTC clock, as a handle the runtime keeps.
        fn zx_utc_reference_get() -> u32;
    }
    #[link(name = "zircon")]
    extern "C" {
        fn zx_object_wait_one(handle: u32, signals: u32, deadline: i64, observed: *mut u32) -> i32;
    }
    // SAFETY: takes no arguments; the handle it returns is only borrowed,
    // and is not closed here.
    let clock = unsafe { zx_utc_reference_get() };
    if clock == ZX_HANDLE_INVALID {
        return true;
    }
    let mut observed = 0;
    // SAFETY: `observed` is a valid place for the signals; a deadline in the
    // past makes this a read of them that does not wait.
    let status = unsafe {
        zx_object_wait_one(
            clock,
            ZX_CLOCK_STARTED,
            ZX_TIME_INFINITE_PAST,
            &mut observed,
        )
    };
    !(status == ZX_ERR_TIMED_OUT && observed & ZX_CLOCK_STARTED == 0)
}

/// Each step moves the time to one certificate's `notBefore`, and a relay's
/// chain has two or three. This bounds the steps whatever the chain holds.
const MAX_STEPS: usize = 4;

#[derive(Debug)]
struct UnsetClockVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    clock_started: fn() -> bool,
    warned: AtomicBool,
}

impl UnsetClockVerifier {
    fn new(inner: Arc<dyn ServerCertVerifier>, clock_started: fn() -> bool) -> Self {
        Self {
            inner,
            clock_started,
            warned: AtomicBool::new(false),
        }
    }
}

impl ServerCertVerifier for UnsetClockVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let mut at = now;
        let mut steps = 0;
        loop {
            match self.inner.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                at,
            ) {
                Err(Error::InvalidCertificate(CertificateError::NotValidYetContext {
                    not_before,
                    ..
                })) if steps < MAX_STEPS && not_before > at && !(self.clock_started)() => {
                    if !self.warned.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            "the system clock is not set yet: relay certificates are \
                             checked as of when they were issued, until it is"
                        );
                    }
                    at = not_before;
                    steps += 1;
                }
                result => return result,
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }

    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use iroh::tls::CaTlsConfig;
    use rcgen::{
        date_time_ymd, BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair,
    };

    use super::*;

    const RELAY: &str = "relay.example";

    /// A relay's certificate, the intermediate that issued it, and the root.
    struct Chain {
        relay: CertificateDer<'static>,
        intermediate: CertificateDer<'static>,
        roots: Vec<CertificateDer<'static>>,
    }

    fn params(names: Vec<String>, years: (i32, i32), ca: bool) -> CertificateParams {
        let mut params = CertificateParams::new(names).unwrap();
        params.not_before = date_time_ymd(years.0, 1, 1);
        params.not_after = date_time_ymd(years.1, 1, 1);
        if ca {
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        }
        params
    }

    fn chain(root: (i32, i32), intermediate: (i32, i32), relay: (i32, i32)) -> Chain {
        let root =
            CertifiedIssuer::self_signed(params(vec![], root, true), KeyPair::generate().unwrap())
                .unwrap();
        let intermediate = CertifiedIssuer::signed_by(
            params(vec![], intermediate, true),
            KeyPair::generate().unwrap(),
            &root,
        )
        .unwrap();
        let key = KeyPair::generate().unwrap();
        let relay = params(vec![RELAY.into()], relay, false)
            .signed_by(&key, &intermediate)
            .unwrap();
        Chain {
            relay: relay.der().clone(),
            intermediate: intermediate.der().clone(),
            roots: vec![root.der().clone()],
        }
    }

    /// The middle of `year`, well clear of certificates dated 1 January.
    fn mid(year: i32) -> UnixTime {
        let secs = date_time_ymd(year, 7, 1).unix_timestamp();
        UnixTime::since_unix_epoch(Duration::from_secs(secs.try_into().unwrap()))
    }

    fn started() -> bool {
        true
    }

    fn not_started() -> bool {
        false
    }

    fn verify(
        chain: &Chain,
        name: &str,
        year: i32,
        clock_started: fn() -> bool,
    ) -> Result<ServerCertVerified, Error> {
        let inner = CaTlsConfig::custom_roots(chain.roots.clone())
            .server_cert_verifier(iroh::tls::default_provider())
            .unwrap();
        let verifier = UnsetClockVerifier::new(inner, clock_started);
        verifier.verify_server_cert(
            &chain.relay,
            std::slice::from_ref(&chain.intermediate),
            &ServerName::try_from(name.to_owned()).unwrap(),
            &[],
            mid(year),
        )
    }

    fn not_valid_yet(result: Result<ServerCertVerified, Error>) -> bool {
        matches!(
            result,
            Err(Error::InvalidCertificate(
                CertificateError::NotValidYetContext { .. }
            ))
        )
    }

    #[test]
    fn a_set_clock_still_refuses_a_certificate_from_the_future() {
        let chain = chain((2020, 2040), (2020, 2040), (2030, 2031));
        assert!(not_valid_yet(verify(&chain, RELAY, 2026, started)));
    }

    #[test]
    fn an_unset_clock_accepts_a_certificate_from_the_future() {
        let chain = chain((2020, 2040), (2020, 2040), (2030, 2031));
        verify(&chain, RELAY, 2026, not_started).unwrap();
    }

    #[test]
    fn an_unset_clock_moves_past_each_certificate_in_the_way() {
        // The intermediate starts after the relay's own certificate, so the
        // check moves twice.
        let chain = chain((2020, 2040), (2031, 2035), (2030, 2033));
        verify(&chain, RELAY, 2026, not_started).unwrap();
    }

    #[test]
    fn an_unset_clock_still_refuses_an_expired_certificate() {
        let chain = chain((2020, 2040), (2020, 2040), (2021, 2022));
        let result = verify(&chain, RELAY, 2026, not_started);
        assert!(matches!(
            result,
            Err(Error::InvalidCertificate(
                CertificateError::ExpiredContext { .. }
            ))
        ));
    }

    #[test]
    fn an_unset_clock_still_checks_the_name() {
        let chain = chain((2020, 2040), (2020, 2040), (2030, 2031));
        let result = verify(&chain, "other.example", 2026, not_started);
        assert!(matches!(
            result,
            Err(Error::InvalidCertificate(
                CertificateError::NotValidForNameContext { .. }
            ))
        ));
    }

    #[test]
    fn an_unset_clock_still_checks_the_signatures() {
        let chain = chain((2020, 2040), (2020, 2040), (2030, 2031));
        // Trusting another root of the same name: the chain leads to it, and
        // its key did not sign the intermediate.
        let stranger = self::chain((2020, 2040), (2020, 2040), (2020, 2040));
        let inner = CaTlsConfig::custom_roots(stranger.roots)
            .server_cert_verifier(iroh::tls::default_provider())
            .unwrap();
        let verifier = UnsetClockVerifier::new(inner, not_started);
        let result = verifier.verify_server_cert(
            &chain.relay,
            std::slice::from_ref(&chain.intermediate),
            &ServerName::try_from(RELAY).unwrap(),
            &[],
            mid(2026),
        );
        assert!(matches!(
            result,
            Err(Error::InvalidCertificate(CertificateError::BadSignature))
        ));
    }
}
