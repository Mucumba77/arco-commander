use crate::files;
use aes::Aes256;
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use ctr::Ctr128BE;
use ctr::cipher::{KeyIvInit, StreamCipher};
use std::io::{self, Read, Seek, Write};
use std::sync::atomic::AtomicBool;
use zeroize::Zeroizing;

pub const SUFFIX: &str = ".aesctr.enc";
pub const OVERHEAD: u64 = 32;
const MAGIC: &[u8; 16] = b"aesctr..........";
const NAME_LIMIT: usize = 255;

pub struct Key(Zeroizing<[u8; 32]>);

impl Key {
    pub fn from_hex(text: &str) -> io::Result<Self> {
        let text = text.trim();
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Der WinSCP-Dateischlüssel benötigt genau 64 Hexadezimalzeichen.",
            )
        };
        if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let mut bytes = Zeroizing::new([0; 32]);
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte =
                u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).map_err(|_| invalid())?;
        }
        Ok(Self(bytes))
    }

    fn cipher(&self, salt: &[u8; 16]) -> Ctr128BE<Aes256> {
        Ctr128BE::new((&*self.0).into(), salt.into())
    }

    pub fn encrypt_name(&self, name: &str) -> io::Result<String> {
        self.encrypt_name_with_salt(name, salt()?)
    }

    fn encrypt_name_with_salt(&self, name: &str, salt: [u8; 16]) -> io::Result<String> {
        validate_name(name)?;
        let mut bytes = salt.to_vec();
        bytes.extend_from_slice(name.as_bytes());
        self.cipher(&salt)
            .try_apply_keystream(&mut bytes[16..])
            .map_err(|_| invalid_format())?;
        let encoded = STANDARD_NO_PAD.encode(bytes).replace('/', "_") + SUFFIX;
        if encoded.len() > NAME_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Der verschlüsselte Name überschreitet 255 Bytes.",
            ));
        }
        Ok(encoded)
    }

    pub fn decrypt_name(&self, name: &str) -> io::Result<Option<String>> {
        let Some(encoded) = name.strip_suffix(SUFFIX) else {
            return Ok(None);
        };
        if name.len() > NAME_LIMIT {
            return Err(invalid_format());
        }
        let mut bytes = STANDARD_NO_PAD
            .decode(encoded.replace('_', "/"))
            .map_err(|_| invalid_format())?;
        let salt: [u8; 16] = bytes
            .get(..16)
            .ok_or_else(invalid_format)?
            .try_into()
            .expect("16 salt bytes");
        self.cipher(&salt)
            .try_apply_keystream(&mut bytes[16..])
            .map_err(|_| invalid_format())?;
        let plain = std::str::from_utf8(&bytes[16..]).map_err(|_| invalid_format())?;
        validate_name(plain).map_err(|_| invalid_format())?;
        Ok(Some(plain.to_owned()))
    }

    pub fn encrypt_file(
        &self,
        source: impl Read,
        destination: impl Write,
        cancel: &AtomicBool,
    ) -> io::Result<u64> {
        self.encrypt_file_with_salt(source, destination, salt()?, cancel)
    }

    fn encrypt_file_with_salt(
        &self,
        mut source: impl Read,
        mut destination: impl Write,
        salt: [u8; 16],
        cancel: &AtomicBool,
    ) -> io::Result<u64> {
        let mut buffer = [0; 64 * 1024];
        files::check_cancel(cancel)?;
        let len = source.read(&mut buffer)?;
        if len == 0 {
            return Ok(0);
        }
        destination.write_all(MAGIC)?;
        destination.write_all(&salt)?;
        let mut cipher = self.cipher(&salt);
        cipher
            .try_apply_keystream(&mut buffer[..len])
            .map_err(|_| invalid_format())?;
        destination.write_all(&buffer[..len])?;
        transform(source, destination, cipher, buffer, cancel).map(|rest| rest + len as u64)
    }

    pub fn prepare_resumable_upload(
        &self,
        name: &str,
        scope: &[&[u8]],
        source: &mut (impl Read + Seek),
        destination: impl Write,
        cancel: &AtomicBool,
    ) -> io::Result<(String, u64)> {
        fn digest_source(mut source: impl Read, cancel: &AtomicBool) -> io::Result<blake3::Hash> {
            let mut digest = blake3::Hasher::new();
            let mut buf = [0; 64 * 1024];
            loop {
                files::check_cancel(cancel)?;
                let count = source.read(&mut buf)?;
                if count == 0 {
                    return Ok(digest.finalize());
                }
                digest.update(&buf[..count]);
            }
        }

        source.rewind()?;
        let expected = digest_source(&mut *source, cancel)?;
        source.rewind()?;
        // Resume needs the same ciphertext after reconnecting. Bind the independent
        // name and file salts to the key, destination and complete source bytes.
        let salts = self.resume_tag(
            "Arco WinSCP encrypted upload resume v1",
            scope
                .iter()
                .copied()
                .chain([name.as_bytes(), expected.as_bytes().as_slice()]),
        );
        let salts = salts.as_bytes();
        let name = self.encrypt_name_with_salt(name, salts[..16].try_into().expect("name salt"))?;
        let mut source = HashingReader(source, blake3::Hasher::new());
        let size = self.encrypt_file_with_salt(
            &mut source,
            destination,
            salts[16..].try_into().expect("file salt"),
            cancel,
        )?;
        if source.1.finalize() != expected {
            return Err(io::Error::other(
                "Die lokale Uploadquelle hat sich geändert.",
            ));
        }
        Ok((name, size))
    }

    pub fn overwrite_revision(&self, name: &str, modified: &str, digest: &str) -> [u8; 32] {
        *self
            .resume_tag(
                "Arco WinSCP overwrite revision v1",
                [name.as_bytes(), modified.as_bytes(), digest.as_bytes()],
            )
            .as_bytes()
    }

    fn resume_tag<'a>(
        &self,
        context: &str,
        fields: impl IntoIterator<Item = &'a [u8]>,
    ) -> blake3::Hash {
        let resume_key = Zeroizing::new(blake3::derive_key(context, self.0.as_ref()));
        let mut identity = blake3::Hasher::new_keyed(&resume_key);
        for field in fields {
            identity.update(&(field.len() as u64).to_le_bytes());
            identity.update(field);
        }
        identity.finalize()
    }

    pub fn decrypt_file(
        &self,
        mut source: impl Read,
        destination: impl Write,
        cancel: &AtomicBool,
    ) -> io::Result<u64> {
        let mut header = [0; 16];
        files::check_cancel(cancel)?;
        if source.read(&mut header[..1])? == 0 {
            return Ok(0);
        }
        source.read_exact(&mut header[1..])?;
        if &header != MAGIC {
            return Err(invalid_format());
        }
        let mut salt = [0; 16];
        source.read_exact(&mut salt)?;
        let size = transform(
            source,
            destination,
            self.cipher(&salt),
            [0; 64 * 1024],
            cancel,
        )?;
        if size == 0 {
            return Err(invalid_format());
        }
        Ok(size)
    }
}

struct HashingReader<R>(R, blake3::Hasher);

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let count = self.0.read(data)?;
        self.1.update(&data[..count]);
        Ok(count)
    }
}

pub fn plain_size(size: u64) -> io::Result<u64> {
    match size {
        0 => Ok(0),
        value if value > OVERHEAD => Ok(value - OVERHEAD),
        _ => Err(invalid_format()),
    }
}

fn transform(
    mut source: impl Read,
    mut destination: impl Write,
    mut cipher: Ctr128BE<Aes256>,
    mut buffer: [u8; 64 * 1024],
    cancel: &AtomicBool,
) -> io::Result<u64> {
    let mut total = 0;
    loop {
        files::check_cancel(cancel)?;
        let len = source.read(&mut buffer)?;
        if len == 0 {
            return Ok(total);
        }
        cipher
            .try_apply_keystream(&mut buffer[..len])
            .map_err(|_| invalid_format())?;
        destination.write_all(&buffer[..len])?;
        total += len as u64;
    }
}

fn salt() -> io::Result<[u8; 16]> {
    let mut salt = [0; 16];
    getrandom::fill(&mut salt).map_err(io::Error::other)?;
    Ok(salt)
}

fn validate_name(name: &str) -> io::Result<()> {
    files::leaf_name(name.as_ref()).map(|_| ())
}

fn invalid_format() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Der WinSCP-Schlüssel oder das verschlüsselte Format ist ungültig.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_standard_aes256_ctr_vector_and_checks_packet_shape() {
        let key = Key::from_hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
            .unwrap();
        let mut encoded = MAGIC.to_vec();
        encoded.extend([
            0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd,
            0xfe, 0xff,
        ]);
        encoded.extend([
            0x60, 0x1e, 0xc3, 0x13, 0x77, 0x57, 0x89, 0xa5, 0xb7, 0xa7, 0xf5, 0x04, 0xbb, 0xf3,
            0xd2, 0x28,
        ]);
        let cancel = AtomicBool::new(false);
        let mut plain = Vec::new();
        assert_eq!(
            key.decrypt_file(encoded.as_slice(), &mut plain, &cancel)
                .unwrap(),
            16
        );
        assert_eq!(
            plain,
            [
                0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
                0x17, 0x2a
            ]
        );
        assert!(
            key.decrypt_file(&encoded[..32], io::sink(), &cancel)
                .is_err()
        );
        assert!(
            key.decrypt_file(&encoded[..31], io::sink(), &cancel)
                .is_err()
        );
        assert!(
            key.decrypt_file(
                b"invalid file magic and content".as_slice(),
                io::sink(),
                &cancel
            )
            .is_err()
        );
        assert_eq!(
            key.encrypt_file(io::empty(), io::sink(), &cancel).unwrap(),
            0
        );
    }

    #[test]
    fn handles_utf8_names_and_rejects_unsafe_components() {
        let key = Key::from_hex(&"75".repeat(32)).unwrap();
        let name = "Übersicht + Projekt.txt";
        let encoded = key.encrypt_name(name).unwrap();
        assert!(encoded.ends_with(SUFFIX));
        assert!(!encoded.contains('/'));
        assert_eq!(key.decrypt_name(&encoded).unwrap().as_deref(), Some(name));
        assert!(key.decrypt_name("plain.txt").unwrap().is_none());
        for unsafe_name in ["../Ordner", ".", "NUL.txt", "a\\b", "datei:stream"] {
            assert!(key.encrypt_name(unsafe_name).is_err());
        }
        assert!(Key::from_hex("1").is_err());
        assert!(key.encrypt_name(&"ä".repeat(100)).is_err());
    }

    #[test]
    fn resumed_ciphertext_only_repeats_for_the_same_context_and_content() {
        let key = Key::from_hex(&"75".repeat(32)).unwrap();
        let cancel = AtomicBool::new(false);
        let prepare = |context: &[u8], data: &[u8]| {
            let mut ciphertext = Vec::new();
            let (name, size) = key
                .prepare_resumable_upload(
                    "Datei.bin",
                    &[context],
                    &mut io::Cursor::new(data),
                    &mut ciphertext,
                    &cancel,
                )
                .unwrap();
            assert_eq!(size, data.len() as u64);
            (name, ciphertext)
        };
        let first = prepare(b"source directory", b"first revision");
        assert_eq!(first, prepare(b"source directory", b"first revision"));
        for different in [
            prepare(b"other directory", b"first revision"),
            prepare(b"source directory", b"other revision"),
        ] {
            assert_ne!(first.0, different.0);
            assert_ne!(first.1[16..32], different.1[16..32]);
        }
    }
}
