//! Resolve temporary credentials just before sending. These credentials never
//! enter the provider settings or the conversation transcript.
use aws_config::{BehaviorVersion, Region};
use aws_credential_types::provider::ProvideCredentials;
use aws_sigv4::http_request::{sign, SignableBody, SignableRequest, SigningSettings};
use aws_sigv4::sign::v4;
use std::time::SystemTime;

use super::request::{Api, Endpoint};

impl Endpoint<'_> {
    pub async fn headers(
        &self,
        api: Api,
        url: &str,
        body: Option<&str>,
        key: Option<&str>,
    ) -> Result<Vec<(String, String)>, String> {
        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        if api == Api::Messages {
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
        }
        if let Some(key) = key.filter(|k| !k.is_empty()) {
            headers.push(if api == Api::Messages {
                ("x-api-key".into(), key.to_string())
            } else {
                ("Authorization".into(), format!("Bearer {key}"))
            });
        } else {
            let config = aws_config::defaults(BehaviorVersion::latest())
                .region(Region::new(self.region.to_owned()))
                .load()
                .await;
            let credentials = config
                .credentials_provider()
                .ok_or("No AWS credential provider.")?
                .provide_credentials()
                .await
                .map_err(|_| {
                    "AWS credentials unavailable. Check AWS_PROFILE or set a Bedrock API key."
                })?;
            let signature = self.sign(&credentials, url, body)?;
            headers.extend(signature);
        }
        Ok(headers)
    }

    fn sign(
        &self,
        credentials: &aws_credential_types::Credentials,
        url: &str,
        body: Option<&str>,
    ) -> Result<Vec<(String, String)>, String> {
        let identity = credentials.clone().into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .name(self.service())
            .region(self.region)
            .time(SystemTime::now())
            .settings(SigningSettings::default())
            .build()
            .map_err(|e| e.to_string())?;
        let request = SignableRequest::new(
            if body.is_some() { "POST" } else { "GET" },
            url,
            [("content-type", "application/json")].into_iter(),
            SignableBody::Bytes(body.unwrap_or_default().as_bytes()),
        )
        .map_err(|e| e.to_string())?;
        let (instructions, _) = sign(request, &params.into())
            .map_err(|e| e.to_string())?
            .into_parts();
        Ok(instructions
            .headers()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_service_region_session_and_body_are_signed() {
        let credentials = aws_credential_types::Credentials::new(
            "test-id",
            "test-secret",
            Some("test-token".into()),
            None,
            "test",
        );
        for (base, service) in [
            (
                "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1",
                "bedrock",
            ),
            (
                "https://bedrock-mantle.us-east-1.api.aws/v1",
                "bedrock-mantle",
            ),
        ] {
            let ep = Endpoint::parse(base).unwrap();
            let url = format!("{base}/chat/completions");
            let signed = ep.sign(&credentials, &url, Some("{}")).unwrap();
            assert!(signed
                .iter()
                .any(|(key, value)| key == "x-amz-security-token" && value == "test-token"));
            assert!(signed.iter().any(|(key, value)| key == "authorization"
                && value.contains(&format!("/us-east-1/{service}/aws4_request"))));
            assert_ne!(signed, ep.sign(&credentials, &url, Some("{ }")).unwrap());
        }
    }
}
