//! Shared credential-path policy for workspace tools and indexing.

use std::path::{Component, Path};

/// Whether a workspace-relative path has a credential-like component.
///
/// Matches ASCII case-insensitively. Environment templates and public SSH
/// keys are allowed unless another component of the path is denied.
#[inline]
#[must_use = "the result tells callers whether to skip the path"]
pub fn is_credential_path(rel_path: &str) -> bool {
    let mut in_docker = false;
    for component in Path::new(rel_path).components() {
        let Component::Normal(os_name) = component else {
            continue;
        };
        let Some(name) = os_name.to_str() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if is_credential_component(&lower) || (in_docker && lower == "config.json") {
            return true;
        }
        in_docker = lower == ".docker";
    }
    false
}

/// Classify one already lowercased path component.
fn is_credential_component(name: &str) -> bool {
    const SSH_KEY_PREFIXES: &[&str] = &["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"];
    const CREDENTIAL_SUFFIXES: &[&str] = &[
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".ppk",
        ".tfvars",
        ".tfvars.json",
        ".tfstate",
        ".tfstate.backup",
    ];
    let extension = Path::new(name).extension();

    matches!(
        name,
        ".git"
            | ".ssh"
            | ".aws"
            | ".gnupg"
            | ".kube"
            | "terraform.tfstate.d"
            | ".npmrc"
            | ".pypirc"
            | ".netrc"
            | "_netrc"
            | ".git-credentials"
            | ".pgpass"
            | ".htpasswd"
            | ".dockercfg"
            | "kubeconfig"
            | "credentials"
            | "credentials.json"
            | "secrets.yml"
            | "secrets.yaml"
    ) || name == ".env"
        || (name.starts_with(".env.")
            && !matches!(
                name,
                ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
            ))
        || (name.starts_with("client_secret")
            && extension.is_some_and(|suffix| suffix.eq_ignore_ascii_case("json")))
        || (!extension.is_some_and(|suffix| suffix.eq_ignore_ascii_case("pub"))
            && SSH_KEY_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix)))
        || CREDENTIAL_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::is_credential_path;

    #[test]
    fn credential_path_patterns_and_exceptions() {
        for path in [
            ".git/config",
            "./.git/config",
            "sub/.git/HEAD",
            ".SSH/config",
            "config/.Aws/config",
            ".gnupg/pubring.gpg",
            ".kube/config",
            "environments/terraform.tfstate.d/default/config.rs",
            "deploy/.DOCKER/./CONFIG.JSON",
            ".env",
            "config/.env.production",
            ".ENV",
            ".env.example.backup",
            "tls/server.PEM",
            "config/master.key",
            "tls/server.p12",
            "tls/server.pfx",
            "tls/server.jks",
            "tls/server.keystore",
            "tls/server.ppk",
            "keys/id_rsa",
            "keys/id_dsa_backup",
            "keys/ID_ECDSA",
            "keys/id_ed25519-work",
            ".npmrc",
            ".pypirc",
            ".netrc",
            "_netrc",
            ".git-credentials",
            ".pgpass",
            ".htpasswd",
            ".dockercfg",
            "kubeconfig",
            "credentials",
            "credentials.json",
            "client_secret.json",
            "client_secret_app.JSON",
            "prod.tfvars",
            "prod.tfvars.json",
            "terraform.tfstate",
            "terraform.tfstate.backup",
            "secrets.yml",
            "secrets.yaml",
            ".aws/.env.sample",
            ".ssh/id_rsa.pub",
        ] {
            assert!(is_credential_path(path), "should deny {path}");
        }
        for path in [
            ".env.example",
            "docs/.ENV.SAMPLE",
            ".env.template",
            ".env.dist",
            "keys/id_rsa.pub",
            "keys/id_dsa.pub",
            "keys/id_ecdsa_work.PUB",
            "keys/id_ed25519.pub",
            ".gitignore",
            "src/git.rs",
            "src/lib.rs",
            ".docker",
            ".docker/other.json",
            ".docker/nested/config.json",
            "docs/config.json",
            "config/example.env",
            "docs/credentials.md",
            "docs/client_secret_example.md",
        ] {
            assert!(!is_credential_path(path), "should allow {path}");
        }
    }
}
