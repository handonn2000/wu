use crate::{CatalogFailure, CatalogFailureCode, HarnessError};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_errors_have_conservative_stable_codes() {
        for (message, expected) in [
            ("not logged in", CatalogFailureCode::AuthRequired),
            ("Authentication failed", CatalogFailureCode::AuthRequired),
            ("unauthenticated", CatalogFailureCode::AuthRequired),
            ("invalid API key", CatalogFailureCode::AuthRequired),
            ("HTTP 401", CatalogFailureCode::AuthRequired),
            ("status: 403", CatalogFailureCode::AuthRequired),
            ("spawn ENOENT", CatalogFailureCode::MissingExecutable),
            ("operation timed out", CatalogFailureCode::Timeout),
            ("model v401 not found", CatalogFailureCode::Failed),
            ("rate limit 429", CatalogFailureCode::Failed),
        ] {
            assert_eq!(
                CatalogFailure::classify(&HarnessError::Protocol(message.into())),
                expected,
                "{message}"
            );
        }
        assert_eq!(
            CatalogFailure::classify(&HarnessError::NotInstalled("cli".into())),
            CatalogFailureCode::MissingExecutable
        );
        assert_eq!(
            CatalogFailure::classify(&std::io::Error::from(std::io::ErrorKind::NotFound).into()),
            CatalogFailureCode::MissingExecutable
        );
        let failure = CatalogFailure {
            code: CatalogFailureCode::Timeout,
            message: "custom deadline".into(),
        };
        assert_eq!(
            CatalogFailure::from(HarnessError::from(failure)).code,
            CatalogFailureCode::Timeout
        );
    }
}
