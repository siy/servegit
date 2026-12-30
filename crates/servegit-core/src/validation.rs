/// Strict slug validation for orgs, repos, and principal names.
/// Must start with [a-z0-9], contain only [a-z0-9._-], no `..`, max 63 chars.
pub fn validate_slug(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 63 {
        return Err("identifier must be 1..=63 characters".into());
    }
    if s.contains("..") {
        return Err("identifier must not contain '..'".into());
    }
    let bytes = s.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err("identifier must start with a lowercase letter or digit".into());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("identifier may contain only [a-z0-9._-]".into());
    }
    if s.ends_with(".git") {
        return Err("identifier must not end with '.git'".into());
    }
    Ok(())
}

/// Validates a full 40-char lowercase hexadecimal Git SHA-1 object ID.
pub fn validate_oid(s: &str) -> Result<(), String> {
    if s.len() != 40 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!("invalid 40-char lowercase hex OID: '{s}'"));
    }
    Ok(())
}

/// Validates a branch name (matching `git check-ref-format --branch` rules, no leading `-`, no `refs/`).
pub fn validate_branch_name(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 255 {
        return Err("branch name must be 1..=255 characters".into());
    }
    if s == "@" || s.starts_with('-') || s.starts_with('/') || s.ends_with('/') || s.ends_with('.') {
        return Err("invalid branch name boundary characters".into());
    }
    if s.starts_with("refs/") || s.contains("..") || s.contains("//") || s.contains("@{") {
        return Err("invalid branch name syntax".into());
    }
    for component in s.split('/') {
        if component.is_empty() || component.starts_with('.') || component.ends_with(".lock") {
            return Err("invalid branch path component".into());
        }
    }
    if s.bytes().any(|b| {
        b <= 0x20 || b == 0x7f || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    }) {
        return Err("branch name contains forbidden characters".into());
    }
    Ok(())
}

/// Parse `<org>/<repo>` repo specifier.
pub fn parse_repo_slug(s: &str) -> Result<(String, String), String> {
    let trimmed = s.strip_suffix(".git").unwrap_or(s);
    let mut parts = trimmed.split('/');
    let org = parts
        .next()
        .ok_or_else(|| "repo must be formatted as <org>/<repo>".to_string())?;
    let repo = parts
        .next()
        .ok_or_else(|| "repo must be formatted as <org>/<repo>".to_string())?;
    if parts.next().is_some() {
        return Err("repo must be formatted as <org>/<repo>".into());
    }
    validate_slug(org)?;
    validate_slug(repo)?;
    Ok((org.to_string(), repo.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_slugs_strictly() {
        assert!(validate_slug("default").is_ok());
        assert!(validate_slug("agent-01_prod.v1").is_ok());
        assert!(validate_slug("-flag").is_err());
        assert!(validate_slug("a..b").is_err());
        assert!(validate_slug("Upper").is_err());
        assert!(validate_slug("repo.git").is_err());
    }

    #[test]
    fn validates_branch_names() {
        assert!(validate_branch_name("main").is_ok());
        assert!(validate_branch_name("feat/agent-123").is_ok());
        assert!(validate_branch_name("-bad").is_err());
        assert!(validate_branch_name("refs/heads/main").is_err());
        assert!(validate_branch_name("a..b").is_err());
        assert!(validate_branch_name("a.lock").is_err());
    }
}
