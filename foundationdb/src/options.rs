include!(concat!(env!("OUT_DIR"), "/options.rs"));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_sensitive_options() {
        let token = "header.payload.signature".to_string();
        let printed = format!("{:?}", TransactionOption::AuthorizationToken(token.clone()));
        assert_eq!(printed, "AuthorizationToken(<redacted>)");
        assert!(
            !format!("{:#?}", TransactionOption::AuthorizationToken(token)).contains("payload")
        );
    }

    #[test]
    fn debug_of_other_options_matches_derive() {
        assert_eq!(
            format!("{:?}", TransactionOption::Timeout(42)),
            "Timeout(42)"
        );
        assert_eq!(
            format!("{:?}", TransactionOption::CausalReadRisky),
            "CausalReadRisky"
        );
        assert_eq!(
            format!(
                "{:?}",
                TransactionOption::DebugTransactionIdentifier("id".into())
            ),
            "DebugTransactionIdentifier(\"id\")"
        );
        assert_eq!(
            format!("{:?}", DatabaseOption::LocationCacheSize(7)),
            "LocationCacheSize(7)"
        );
    }
}
