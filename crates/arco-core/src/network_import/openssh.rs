use super::{SESSION_LIMIT, invalid, require_sites, sites_with_routes};
use crate::profile::{self, FtpProfile, MAX_SSH_JUMPS, SshAgent};
use crate::ssh_host_keys::HostKeyPins;
use crate::winscp::{self, ImportedSite};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use globset::{GlobBuilder, GlobMatcher};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::{fs, io};
use url::Url;

pub fn read_openssh(path: &Path) -> io::Result<Vec<ImportedSite>> {
    let path = std::path::absolute(path)?;
    let keys = match KnownHosts::read(&path.with_file_name("known_hosts")) {
        Ok(keys) => keys,
        Err(error) if error.kind() == io::ErrorKind::NotFound => KnownHosts::default(),
        Err(error) => return Err(error),
    };
    let folder = path
        .parent()
        .ok_or_else(|| invalid("Der OpenSSH-Ordner fehlt."))?;
    let mut graph = Config::default();
    let mut stack = vec![path.canonicalize()?];
    graph.read(
        &profile::read_tc_text(&path)?,
        &[],
        Some(&IncludeRoot {
            folder,
            canonical: folder.canonicalize()?,
        }),
        &mut stack,
    )?;
    graph.sites(&keys)
}

#[derive(Default)]
pub struct KnownHosts(Vec<KnownHost>);

struct KnownHost {
    hosts: String,
    revoked: bool,
    fingerprint: String,
}

impl KnownHosts {
    pub fn read(path: &Path) -> io::Result<Self> {
        Self::parse(&profile::read_tc_text(path)?)
    }

    fn parse(text: &str) -> io::Result<Self> {
        let mut keys = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_whitespace();
            let Some(mut hosts) = fields.next() else {
                continue;
            };
            let revoked = hosts == "@revoked";
            if revoked {
                hosts = fields
                    .next()
                    .ok_or_else(|| invalid("Ungültiger @revoked-Eintrag in known_hosts."))?;
            } else if hosts.starts_with('@') {
                continue;
            }
            let (Some(kind), Some(encoded)) = (fields.next(), fields.next()) else {
                return Err(invalid(
                    "Ein known_hosts-Eintrag enthält keinen öffentlichen Schlüssel.",
                ));
            };
            if !matches!(
                kind,
                "ssh-ed25519"
                    | "ecdsa-sha2-nistp256"
                    | "ecdsa-sha2-nistp384"
                    | "ecdsa-sha2-nistp521"
                    | "ssh-rsa"
            ) {
                continue;
            }
            if encoded.len() > 8192 || keys.len() >= 20_000 {
                return Err(invalid("known_hosts überschreitet die Schlüsselgrenze."));
            }
            let blob = decode(encoded)
                .ok_or_else(|| invalid("Ungültiger öffentlicher Schlüssel in known_hosts."))?;
            let len = u32::try_from(kind.len()).unwrap_or_default().to_be_bytes();
            if !blob.starts_with(&len) || blob.get(4..4 + kind.len()) != Some(kind.as_bytes()) {
                return Err(invalid(
                    "Schlüsseltyp und Schlüsseldaten in known_hosts stimmen nicht überein.",
                ));
            }
            keys.push(KnownHost {
                hosts: hosts.to_owned(),
                revoked,
                fingerprint: format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob))),
            });
        }
        Ok(Self(keys))
    }

    pub fn fingerprint(&self, endpoint: &str) -> io::Result<Option<String>> {
        let url = Url::parse(endpoint).map_err(|_| invalid("Ungültige SSH-Adresse."))?;
        let host = url
            .host_str()
            .ok_or_else(|| invalid("Die SSH-Adresse enthält keinen Server."))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let port = url.port().unwrap_or(22);
        let identity = if port == 22 {
            host.to_owned()
        } else {
            format!("[{host}]:{port}")
        };
        self.lookup(&identity)
    }

    fn lookup(&self, identity: &str) -> io::Result<Option<String>> {
        let revoked: BTreeSet<_> = self
            .0
            .iter()
            .filter(|key| key.revoked)
            .map(|key| key.fingerprint.as_str())
            .collect();
        let mut candidates = BTreeSet::new();
        for key in &self.0 {
            if !key.revoked && known_host_matches(&key.hosts, identity) {
                if revoked.contains(key.fingerprint.as_str()) {
                    return Err(invalid(
                        "known_hosts kennzeichnet einen passenden Schlüssel als widerrufen.",
                    ));
                }
                candidates.insert(key.fingerprint.as_str());
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let pins = candidates.into_iter().collect::<Vec<_>>().join(";");
        Ok(Some(HostKeyPins::parse(&pins)?.to_string()))
    }
}

fn decode(value: &str) -> Option<Vec<u8>> {
    STANDARD
        .decode(value)
        .or_else(|_| STANDARD_NO_PAD.decode(value))
        .ok()
}

fn known_host_matches(list: &str, identity: &str) -> bool {
    if let Some((salt, hash)) = list
        .strip_prefix("|1|")
        .and_then(|value| value.split_once('|'))
    {
        let (Some(salt), Some(hash)) = (decode(salt), decode(hash)) else {
            return false;
        };
        if salt.len() != 20 || hash.len() != 20 {
            return false;
        }
        let Ok(mut mac) = Hmac::<sha1_modern::Sha1>::new_from_slice(&salt) else {
            return false;
        };
        mac.update(identity.as_bytes());
        return mac.verify_slice(&hash).is_ok();
    }
    // Copy only concrete host keys. A wildcard is too broad for an explicit profile pin.
    list.split(',')
        .any(|pattern| pattern.eq_ignore_ascii_case(identity))
        && !list.split(',').any(|pattern| pattern.starts_with('!'))
}

type HostPatterns = Arc<[(bool, GlobMatcher)]>;

struct Section {
    conditions: Vec<HostPatterns>,
    fields: Vec<(String, String)>,
}

fn matches(conditions: &[HostPatterns], alias: &str) -> bool {
    conditions.iter().all(|patterns| {
        let mut matched = false;
        for (excluded, pattern) in patterns.iter() {
            if pattern.is_match(alias) {
                if *excluded {
                    return false;
                }
                matched = true;
            }
        }
        matched
    })
}

#[derive(Default)]
struct Config {
    sections: Vec<Section>,
    aliases: BTreeMap<String, String>,
    lines: usize,
    files: usize,
}

impl Config {
    fn read(
        &mut self,
        text: &str,
        inherited: &[HostPatterns],
        root: Option<&IncludeRoot>,
        stack: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        let mut conditions = inherited.to_vec();
        let mut fields = Vec::new();
        for line in text.lines() {
            self.lines += 1;
            if self.lines > 12_000 || line.len() > 16 * 1024 {
                return Err(invalid(
                    "OpenSSH erlaubt beim Import bis zu 12000 Zeilen mit jeweils höchstens 16 KiB.",
                ));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let key_end = trimmed
                .find(|ch: char| ch.is_whitespace() || ch == '=')
                .unwrap_or(trimmed.len());
            let directive = trimmed[..key_end].to_ascii_lowercase();
            let value = trimmed[key_end..]
                .trim_start()
                .trim_start_matches('=')
                .trim_start();
            let words = config_words(value)?;
            if directive == "match" {
                return Err(invalid(
                    "OpenSSH Match braucht einen separaten Export ohne diese Anweisung.",
                ));
            }
            if directive == "include" {
                self.append(&conditions, &mut fields);
                let root =
                    root.ok_or_else(|| invalid("OpenSSH Include benötigt einen Importordner."))?;
                if words.is_empty() || stack.len() >= 9 {
                    return Err(invalid(
                        "Ungültige oder zu tief verschachtelte OpenSSH-Include-Anweisung.",
                    ));
                }
                for word in words {
                    for path in root.expand(&word)? {
                        if stack.contains(&path) || self.files >= 128 {
                            return Err(invalid(
                                "OpenSSH Include enthält einen Kreis oder zu viele Dateien.",
                            ));
                        }
                        self.files += 1;
                        let included = profile::read_tc_text(&path)?;
                        stack.push(path);
                        self.read(&included, &conditions, Some(root), stack)?;
                        stack.pop();
                    }
                }
                continue;
            }
            if directive == "host" {
                self.append(&conditions, &mut fields);
                conditions.truncate(inherited.len());
                let mut patterns = Vec::new();
                for word in words {
                    let excluded = word.starts_with('!');
                    let pattern = word.strip_prefix('!').unwrap_or(&word);
                    if !pattern.contains(['*', '?']) && !excluded && matches(inherited, pattern) {
                        self.aliases
                            .entry(word.to_ascii_lowercase())
                            .or_insert_with(|| word.clone());
                    }
                    let escaped = pattern
                        .replace('[', "\\[")
                        .replace(']', "\\]")
                        .replace('{', "\\{")
                        .replace('}', "\\}");
                    let glob = GlobBuilder::new(&escaped)
                        .case_insensitive(true)
                        .build()
                        .map_err(|_| {
                            invalid("Ungültiges Host-Muster in der OpenSSH-Konfiguration.")
                        })?;
                    patterns.push((excluded, glob.compile_matcher()));
                }
                if patterns.is_empty() || self.aliases.len() > SESSION_LIMIT {
                    return Err(invalid(
                        "Ungültiger Host-Abschnitt oder mehr als 2000 OpenSSH-Profile.",
                    ));
                }
                conditions.push(patterns.into());
            } else if !words.is_empty()
                || matches!(directive.as_str(), "proxyjump" | "proxycommand")
            {
                fields.push((directive, words.join(" ")));
            }
        }
        self.append(&conditions, &mut fields);
        Ok(())
    }

    fn append(&mut self, conditions: &[HostPatterns], fields: &mut Vec<(String, String)>) {
        if !fields.is_empty() {
            self.sections.push(Section {
                conditions: conditions.to_vec(),
                fields: std::mem::take(fields),
            });
        }
    }

    fn sites(self, keys: &KnownHosts) -> io::Result<Vec<ImportedSite>> {
        let aliases = self
            .aliases
            .into_values()
            .map(|alias| (alias, ()))
            .collect();
        require_sites(sites_with_routes(aliases, |alias, ()| {
            let target = ssh_site(alias, &self.sections, keys, None)?;
            let mut jumps = Vec::new();
            if let Some(route) = target.jump_route()? {
                let mut seen = BTreeSet::from([endpoint(&target.profile)]);
                append_jumps(route, &self.sections, keys, &mut seen, &mut jumps)?;
            }
            Ok((target.profile, jumps))
        }))
    }
}

struct IncludeRoot<'a> {
    folder: &'a Path,
    canonical: PathBuf,
}

impl IncludeRoot<'_> {
    fn expand(&self, word: &str) -> io::Result<Vec<PathBuf>> {
        if word.starts_with('~') || word.contains(['%', '$']) {
            return Err(invalid(
                "OpenSSH Include benötigt einen Pfad im Importordner ohne Platzhalter für Benutzer oder Variablen.",
            ));
        }
        let requested = Path::new(word);
        let relative = if requested.is_absolute() {
            requested
                .strip_prefix(self.folder)
                .map_err(|_| self.outside())?
        } else {
            requested
        };
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(self.outside());
        }
        let (Some(parent), Some(name)) = (
            relative.parent(),
            relative.file_name().and_then(|name| name.to_str()),
        ) else {
            return Err(invalid("OpenSSH Include benötigt einen Dateinamen."));
        };
        if parent.to_string_lossy().contains(['*', '?', '[', ']']) {
            return Err(invalid(
                "OpenSSH Include unterstützt Suchmuster im Dateinamen.",
            ));
        }
        let parent = match self.folder.join(parent).canonicalize() {
            Ok(path) if path.starts_with(&self.canonical) => path,
            Ok(_) => return Err(self.outside()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut paths = Vec::new();
        if name.contains(['*', '?', '[']) {
            let pattern = GlobBuilder::new(name)
                .backslash_escape(false)
                .case_insensitive(cfg!(windows))
                .build()
                .map_err(|_| invalid("Ungültiges Dateimuster in OpenSSH Include."))?
                .compile_matcher();
            for entry in fs::read_dir(parent)? {
                let entry = entry?;
                let file_name = entry.file_name();
                if (!file_name.to_string_lossy().starts_with('.') || name.starts_with('.'))
                    && pattern.is_match(&file_name)
                {
                    if paths.len() >= 128 {
                        return Err(invalid("OpenSSH Include findet zu viele Dateien."));
                    }
                    paths.push(entry.path());
                }
            }
            paths.sort();
        } else {
            paths.push(parent.join(name));
        }
        let mut files = Vec::new();
        for path in paths {
            let path = match path.canonicalize() {
                Ok(path) if path.starts_with(&self.canonical) => path,
                Ok(_) => return Err(self.outside()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !path.metadata()?.is_file() {
                return Err(invalid("OpenSSH Include erwartet eine reguläre Datei."));
            }
            files.push(path);
        }
        Ok(files)
    }

    fn outside(&self) -> io::Error {
        invalid("OpenSSH Include muss innerhalb des Importordners bleiben.")
    }
}

fn config_words(input: &str) -> io::Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '\\' if chars
                .peek()
                .is_some_and(|next| matches!(next, '"' | '#' | ' ' | '\\')) =>
            {
                word.push(chars.next().expect("peeked character"));
            }
            '#' if !quoted => break,
            ch if ch.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            ch => word.push(ch),
        }
    }
    if quoted {
        return Err(invalid(
            "Ein Anführungszeichen in der OpenSSH-Konfiguration ist offen.",
        ));
    }
    if !word.is_empty() {
        words.push(word);
    }
    Ok(words)
}

struct Jump {
    host: String,
    user: Option<String>,
    port: Option<u16>,
}

impl Jump {
    fn parse(value: &str) -> io::Result<Self> {
        let invalid_hop = || invalid("Ungültiger SSH-Sprungserver in OpenSSH ProxyJump.");
        let value = value.strip_prefix("ssh://").unwrap_or(value);
        if value.contains(['/', '\\', '%', '#', '?'])
            || value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(invalid_hop());
        }
        let (user, authority) = if let Some((user, authority)) = value.split_once('@') {
            if user.is_empty() || user.contains(':') || authority.contains('@') {
                return Err(invalid_hop());
            }
            (Some(user.to_owned()), authority)
        } else {
            (None, value)
        };
        let url = Url::parse(&format!("ssh://{authority}")).map_err(|_| invalid_hop())?;
        let host = url
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or_else(invalid_hop)?;
        if url.port() == Some(0) || authority.ends_with(':') || host.eq_ignore_ascii_case("none") {
            return Err(invalid_hop());
        }
        Ok(Self {
            host: host.trim_matches(['[', ']']).to_owned(),
            user,
            port: url.port(),
        })
    }
}

struct SshSite<'a> {
    profile: FtpProfile,
    proxy: Option<(&'a str, &'a str)>,
}

impl<'a> SshSite<'a> {
    fn jump_route(&self) -> io::Result<Option<&'a str>> {
        match self.proxy {
            None => Ok(None),
            Some((_, value)) if value.eq_ignore_ascii_case("none") => Ok(None),
            Some(("proxyjump", value)) => Ok(Some(value)),
            _ => Err(invalid(
                "Ein OpenSSH-ProxyCommand muss manuell eingerichtet werden.",
            )),
        }
    }
}

fn endpoint(profile: &FtpProfile) -> (String, String) {
    (profile.address.to_ascii_lowercase(), profile.user.clone())
}

fn append_jumps(
    route: &str,
    sections: &[Section],
    keys: &KnownHosts,
    seen: &mut BTreeSet<(String, String)>,
    jumps: &mut Vec<FtpProfile>,
) -> io::Result<()> {
    for token in route.split(',') {
        if seen.len() > MAX_SSH_JUMPS {
            return Err(invalid(
                "Die SSH-Sprungserverkette darf höchstens acht Server enthalten.",
            ));
        }
        let jump = Jump::parse(token)?;
        let site = ssh_site(&jump.host, sections, keys, Some(&jump))?;
        if !seen.insert(endpoint(&site.profile)) {
            return Err(invalid("Die SSH-Sprungserverkette enthält einen Kreis."));
        }
        // A preceding hop in the explicit list overrides this host's proxy.
        // The first hop may have an independent route of its own.
        if jumps.is_empty()
            && let Some(route) = site.jump_route()?
        {
            append_jumps(route, sections, keys, seen, jumps)?;
        }
        jumps.push(site.profile);
    }
    Ok(())
}

fn ssh_site<'a>(
    alias: &str,
    sections: &'a [Section],
    keys: &KnownHosts,
    overrides: Option<&Jump>,
) -> io::Result<SshSite<'a>> {
    let mut options = BTreeMap::new();
    let mut identity_files = BTreeSet::new();
    let mut proxy = None;
    for section in sections
        .iter()
        .filter(|section| matches(&section.conditions, alias))
    {
        for (key, value) in &section.fields {
            options.entry(key.as_str()).or_insert(value.as_str());
            if key == "identityfile" {
                identity_files.insert(value.as_str());
            }
            if proxy.is_none() && matches!(key.as_str(), "proxyjump" | "proxycommand") {
                proxy = Some((key.as_str(), value.as_str()));
            }
        }
    }
    let value = |key| options.get(key).copied().unwrap_or_default();
    for key in [
        "identityagent",
        "canonicaldomains",
        "userknownhostsfile",
        "globalknownhostsfile",
        "knownhostscommand",
        "revokedhostkeys",
        "hostkeyalgorithms",
        "kexalgorithms",
        "requiredrsasize",
        "certificatefile",
    ] {
        if !matches!(value(key), "" | "none") {
            return Err(invalid(
                "Die SSH-Konfiguration enthält Verbindungs-, Schlüssel- oder Proxyvorgaben, die manuell eingerichtet werden müssen.",
            ));
        }
    }
    if value("canonicalizehostname") == "yes" || !value("gssapiserveridentity").is_empty() {
        return Err(invalid(
            "Ein abweichender Kerberos-Dienstprinzipal oder DNS-Kanonisierung braucht eine manuelle Einrichtung.",
        ));
    }
    if identity_files.len() > 1 {
        return Err(invalid(
            "Mehrere OpenSSH-Schlüsseldateien brauchen eine manuelle Zuordnung.",
        ));
    }
    let keyfile = match identity_files.first().copied().unwrap_or_default() {
        "" | "none" => PathBuf::new(),
        key if key.contains(['%', '$']) => {
            return Err(invalid("Der OpenSSH-Schlüsselpfad enthält Platzhalter."));
        }
        key if key.starts_with("~/") || key.starts_with("~\\") => {
            let home = std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .ok_or_else(|| {
                    invalid("Das Benutzerverzeichnis für die SSH-Schlüsseldatei fehlt.")
                })?;
            PathBuf::from(home).join(&key[2..])
        }
        key => PathBuf::from(key),
    };
    let host = if value("hostname").is_empty() {
        alias.to_owned()
    } else {
        value("hostname").replace("%h", alias)
    };
    let fields = [
        ("hostname", host),
        (
            "portnumber",
            overrides
                .and_then(|jump| jump.port)
                .map_or_else(|| value("port").to_owned(), |port| port.to_string()),
        ),
        (
            "username",
            if let Some(user) = overrides.and_then(|jump| jump.user.as_ref()) {
                user.clone()
            } else if value("user").is_empty() {
                std::env::var("USERNAME")
                    .or_else(|_| std::env::var("USER"))
                    .unwrap_or_default()
            } else {
                value("user").to_owned()
            },
        ),
        (
            "publickeyfile",
            keyfile
                .into_os_string()
                .into_string()
                .map_err(|_| invalid("Ungültiger SSH-Schlüsselpfad."))?,
        ),
        ("timeout", value("connecttimeout").to_owned()),
        (
            "addressfamily",
            match value("addressfamily") {
                "inet" => "1",
                "inet6" => "2",
                _ => "",
            }
            .to_owned(),
        ),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    let mut site = winscp::site(&fields, &BTreeMap::new())?;
    let pin = if value("hostkeyalias").is_empty() {
        keys.fingerprint(&site.address)?
    } else {
        keys.lookup(value("hostkeyalias"))?
    };
    site.ssh_fingerprint = pin.unwrap_or_default();
    site.ssh_keepalive = value("serveraliveinterval")
        .parse()
        .ok()
        .filter(|seconds| (1..=300).contains(seconds));
    site.ssh_kerberos_kex = value("gssapikeyexchange") == "yes";
    if site.ssh_kerberos_kex && site.ssh_private_key.is_some() {
        return Err(invalid(
            "GSSAPI-Schlüsselaustausch in Kombination mit einer privaten SSH-Schlüsseldatei braucht eine manuelle Zuordnung.",
        ));
    }
    if site.ssh_kerberos_kex || value("gssapiauthentication") == "yes" {
        site.ssh_kerberos = Some(String::new());
        site.ssh_kerberos_delegate = value("gssapidelegatecredentials") == "yes";
    } else if value("kbdinteractiveauthentication") == "yes" {
        site.ssh_interactive = true;
    } else if site.ssh_private_key.is_none()
        && value("pubkeyauthentication") == "yes"
        && value("identityagent") != "none"
    {
        site.ssh_agent = Some(SshAgent::OpenSsh);
    }
    Ok(SshSite {
        profile: site,
        proxy,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_config(text: &str, keys: &KnownHosts) -> io::Result<Vec<ImportedSite>> {
        let mut config = Config::default();
        config.read(text, &[], None, &mut Vec::new())?;
        config.sites(keys)
    }

    fn ed25519(byte: u8) -> String {
        let mut blob = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        blob.extend([byte; 32]);
        STANDARD.encode(blob)
    }

    #[test]
    fn ssh_config_uses_first_value_and_host_port_cache_binding() {
        let good = ed25519(1);
        let other = ed25519(2);
        let keys = KnownHosts::parse(&format!(
            "build.example ssh-ed25519 {other}\n[build.example]:2222 ssh-ed25519 {good}"
        ))
        .unwrap();
        let sites = parse_config("Host build\n HostName=build.example\n Port 2222\n User dev\n Host * !build\n User ignored\n Host *\n User fallback\n ServerAliveInterval 30", &keys).unwrap();
        let profile = sites[0].1.as_ref().unwrap();
        assert_eq!(profile.user, "dev");
        assert_eq!(profile.address, "sftp://build.example:2222/");
        assert_eq!(profile.ssh_keepalive, Some(30));
        assert_eq!(
            Some(&profile.ssh_fingerprint),
            keys.lookup("[build.example]:2222").unwrap().as_ref()
        );
        assert_ne!(
            Some(&profile.ssh_fingerprint),
            keys.lookup("build.example").unwrap().as_ref()
        );
        assert!(parse_config("Include other.conf\nHost build", &keys).is_err());
        assert!(
            parse_config("Host build\nProxyCommand example", &keys).unwrap()[0]
                .1
                .is_err()
        );
    }

    #[test]
    fn proxyjump_preserves_connection_order_and_host_key_scope() {
        let keys = KnownHosts::parse(&format!(
            "[bastion.example]:2207 ssh-ed25519 {}\n[entry.example]:2222 ssh-ed25519 {}\n[2001:db8::7]:2227 ssh-ed25519 {}",
            ed25519(1), ed25519(2), ed25519(3),
        )).unwrap();
        let sites = parse_config(
            r#"
Host target
    HostName target.example
    User dev
    ProxyJump override@bastion:2207,ssh://ops@[2001:db8::7]:2227
    ProxyCommand ignored
Host bastion
    HostName bastion.example
    Port 2200
    User normal
    ProxyJump gateway@entry.example:2222
Host 2001:db8::7
    ProxyCommand unused-with-explicit-predecessor
"#,
            &keys,
        )
        .unwrap();
        let profiles: BTreeMap<_, _> = sites
            .into_iter()
            .filter_map(|(name, result)| Some((name, result.ok()?)))
            .collect();
        let target = &profiles["target"];
        assert_eq!(target.user, "dev");
        let last = &profiles[target.ssh_jump.as_ref().unwrap()];
        let middle = &profiles[last.ssh_jump.as_ref().unwrap()];
        let first = &profiles[middle.ssh_jump.as_ref().unwrap()];
        assert!(first.ssh_jump.is_none());
        for (hop, user, endpoint) in [
            (first, "gateway", "sftp://entry.example:2222/"),
            (middle, "override", "sftp://bastion.example:2207/"),
            (last, "ops", "sftp://[2001:db8::7]:2227/"),
        ] {
            assert_eq!(hop.user, user);
            assert_eq!(hop.address, endpoint);
            assert_eq!(
                Some(hop.ssh_fingerprint.clone()),
                keys.fingerprint(endpoint).unwrap()
            );
        }
        assert_eq!(profiles["bastion"].user, "normal");
    }

    #[test]
    fn proxyjump_rejects_cycles_bad_arguments_and_overlong_routes() {
        let sites = parse_config(
            r#"
Host cycle-a
    ProxyJump cycle-b
Host cycle-b
    ProxyJump cycle-a
Host empty
    ProxyJump
Host invalid
    ProxyJump ssh://user:secret@host
Host too-long
    ProxyJump a,b,c,d,e,f,g,h,i
Host command-first
    ProxyCommand configure-manually
    ProxyJump bastion
Host direct
    ProxyJump none
    ProxyCommand ignored
"#,
            &KnownHosts::default(),
        )
        .unwrap();
        assert_eq!(sites.len(), 7);
        for (name, result) in sites {
            if name == "direct" {
                assert!(result.unwrap().ssh_jump.is_none());
            } else {
                assert!(!result.unwrap_err().to_string().contains("secret"));
            }
        }
    }

    #[test]
    fn ssh_include_preserves_order_and_host_scope() {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("config");
        let parts = work.path().join("parts");
        fs::create_dir(&parts).unwrap();
        fs::write(&path, "Include parts/*.conf\nHost build\n Include build.local\n User fallback\nHost other\n User other-user\n").unwrap();
        fs::write(parts.join("20.conf"), "Host *\n Port 9999\n").unwrap();
        fs::write(
            parts.join("10.conf"),
            "Host build\n HostName build.example\n Port 2222\n",
        )
        .unwrap();
        fs::write(
            work.path().join("build.local"),
            "User build-user\nHost other\n User must-not-leak\n",
        )
        .unwrap();
        let sites = read_openssh(&path).unwrap();
        let build = sites[0].1.as_ref().unwrap();
        assert_eq!(build.address, "sftp://build.example:2222/");
        assert_eq!(build.user, "build-user");
        let other = sites[1].1.as_ref().unwrap();
        assert_eq!(other.address, "sftp://other:9999/");
        assert_eq!(other.user, "other-user");

        fs::write(&path, "Include nested.conf\nHost build\n").unwrap();
        fs::write(work.path().join("nested.conf"), "Include config\n").unwrap();
        assert!(
            read_openssh(&path)
                .unwrap_err()
                .to_string()
                .contains("Kreis")
        );
        fs::write(&path, "Include ../untrusted.conf\nHost build\n").unwrap();
        assert!(
            read_openssh(&path)
                .unwrap_err()
                .to_string()
                .contains("Importordner")
        );
    }

    #[test]
    fn known_hosts_binds_hashes_preserves_alternatives_and_rejects_revoked_keys() {
        let salt = [7; 20];
        let mut mac = Hmac::<sha1_modern::Sha1>::new_from_slice(&salt).unwrap();
        mac.update(b"[build.example]:2222");
        let hash = mac.finalize().into_bytes();
        let pattern = format!("|1|{}|{}", STANDARD.encode(salt), STANDARD.encode(hash));
        let key = ed25519(1);
        let other = ed25519(2);
        let keys = KnownHosts::parse(&format!("{pattern} ssh-ed25519 {key}")).unwrap();
        assert!(keys.lookup("build.example").unwrap().is_none());
        assert!(keys.lookup("[build.example]:2222").unwrap().is_some());
        let keys = KnownHosts::parse(&format!(
            "build.example ssh-ed25519 {key}\nbuild.example ssh-ed25519 {other}"
        ))
        .unwrap();
        assert_eq!(
            keys.lookup("build.example")
                .unwrap()
                .unwrap()
                .split(';')
                .count(),
            2
        );
        let keys = KnownHosts::parse(&format!(
            "build.example ssh-ed25519 {key}\n@revoked * ssh-ed25519 {key}"
        ))
        .unwrap();
        assert!(keys.lookup("build.example").is_err());
    }
}
