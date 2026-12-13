//! The CUE cryptographic hash, HMAC, and signature verification packages.

use std::sync::Arc;

use ed25519_dalek::{Signature, VerifyingKey};
use hmac::{Hmac, KeyInit, Mac};

use md5::{Digest as _, Md5};
use rscue_core::value::{
    BottomKind, MaterializedValue, ValidatorConstraint, ValidatorError, ValueView,
};
use sha1::Sha1;
use sha2::{Sha224, Sha256, Sha384, Sha512, Sha512_224, Sha512_256};

use crate::helpers::{require_bytes_or_str, require_str};
use crate::traits::{DefaultStdlibPackage, ParameterizedValidatorBuiltin, StdlibPackage};

/// Builds the `"crypto/sha256"` standard library package.
pub fn build_sha256_package() -> impl StdlibPackage {
    DefaultStdlibPackage::new("crypto/sha256")
        .with_const("Size", MaterializedValue::int(32))
        .with_const("Size224", MaterializedValue::int(28))
        .with_const("BlockSize", MaterializedValue::int(64))
        .with_fn("Sum256", 1, 1, sum256)
        .with_fn("Sum224", 1, 1, sum224)
        .with_fn("Sha256", 1, 1, sum256)
}

/// Builds the `"crypto/sha512"` standard library package.
pub fn build_sha512_package() -> impl StdlibPackage {
    DefaultStdlibPackage::new("crypto/sha512")
        .with_const("Size", MaterializedValue::int(64))
        .with_const("Size224", MaterializedValue::int(28))
        .with_const("Size256", MaterializedValue::int(32))
        .with_const("Size384", MaterializedValue::int(48))
        .with_const("BlockSize", MaterializedValue::int(128))
        .with_fn("Sum512", 1, 1, sum512)
        .with_fn("Sum384", 1, 1, sum384)
        .with_fn("Sum512_224", 1, 1, sum512_224)
        .with_fn("Sum512_256", 1, 1, sum512_256)
        .with_fn("Sha512", 1, 1, sum512)
        .with_fn("Sha384", 1, 1, sum384)
        .with_fn("Sha512_224", 1, 1, sum512_224)
        .with_fn("Sha512_256", 1, 1, sum512_256)
}

/// Builds the `"crypto/md5"` standard library package.
pub fn build_md5_package() -> impl StdlibPackage {
    DefaultStdlibPackage::new("crypto/md5")
        .with_const("Size", MaterializedValue::int(16))
        .with_const("BlockSize", MaterializedValue::int(64))
        .with_fn("Sum", 1, 1, sum_md5)
        .with_fn("Md5", 1, 1, sum_md5)
}

fn sum256(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let data = require_bytes_or_str(args[0], "crypto/sha256.Sum256")?;
    let digest = Sha256::digest(data);
    Ok(MaterializedValue::bytes(digest.to_vec()))
}

fn sum224(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let data = require_bytes_or_str(args[0], "crypto/sha256.Sum224")?;
    let digest = Sha224::digest(data);
    Ok(MaterializedValue::bytes(digest.to_vec()))
}

fn sum512(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let data = require_bytes_or_str(args[0], "crypto/sha512.Sum512")?;
    let digest = Sha512::digest(data);
    Ok(MaterializedValue::bytes(digest.to_vec()))
}

fn sum384(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let data = require_bytes_or_str(args[0], "crypto/sha512.Sum384")?;
    let digest = Sha384::digest(data);
    Ok(MaterializedValue::bytes(digest.to_vec()))
}

fn sum512_224(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let data = require_bytes_or_str(args[0], "crypto/sha512.Sum512_224")?;
    let digest = Sha512_224::digest(data);
    Ok(MaterializedValue::bytes(digest.to_vec()))
}

fn sum512_256(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let data = require_bytes_or_str(args[0], "crypto/sha512.Sum512_256")?;
    let digest = Sha512_256::digest(data);
    Ok(MaterializedValue::bytes(digest.to_vec()))
}

fn sum_md5(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let data = require_bytes_or_str(args[0], "crypto/md5.Sum")?;
    let digest = Md5::digest(data);
    Ok(MaterializedValue::bytes(digest.to_vec()))
}

/// Builds the CUE SHA-1 package.
pub fn build_sha1_package() -> impl StdlibPackage {
    DefaultStdlibPackage::new("crypto/sha1")
        .with_const("Size", MaterializedValue::int(20))
        .with_const("BlockSize", MaterializedValue::int(64))
        .with_fn("Sum", 1, 1, |args| {
            let data = require_bytes_or_str(args[0], "crypto/sha1.Sum")?;
            Ok(MaterializedValue::bytes(Sha1::digest(data).to_vec()))
        })
}

/// Builds the CUE HMAC package.
pub fn build_hmac_package() -> impl StdlibPackage {
    let mut pkg = DefaultStdlibPackage::new("crypto/hmac");
    for name in [
        "MD5",
        "SHA1",
        "SHA224",
        "SHA256",
        "SHA384",
        "SHA512",
        "SHA512_224",
        "SHA512_256",
    ] {
        pkg = pkg.with_const(name, MaterializedValue::string(name));
    }
    pkg.with_fn("Sign", 3, 3, sign)
}

fn sign(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    const NAME: &str = "crypto/hmac.Sign";
    let algorithm = require_str(args[0], NAME)?;
    let key = require_bytes_or_str(args[1], NAME)?;
    let data = require_bytes_or_str(args[2], NAME)?;
    macro_rules! sign {
        ($digest:ty) => {{
            // HMAC accepts keys of any length.
            let mut mac = Hmac::<$digest>::new_from_slice(key).expect("HMAC key");
            mac.update(data);
            mac.finalize().into_bytes().to_vec()
        }};
    }
    let digest = match algorithm {
        "MD5" => sign!(Md5),
        "SHA1" => sign!(Sha1),
        "SHA224" => sign!(Sha224),
        "SHA256" => sign!(Sha256),
        "SHA384" => sign!(Sha384),
        "SHA512" => sign!(Sha512),
        "SHA512_224" => sign!(Sha512_224),
        "SHA512_256" => sign!(Sha512_256),
        _ => {
            return Err(ValidatorError::new(
                BottomKind::EvalError,
                "unsupported hash function",
            ));
        }
    };
    Ok(MaterializedValue::bytes(digest))
}

/// Builds the CUE Ed25519 verification package.
pub fn build_ed25519_package() -> impl StdlibPackage {
    DefaultStdlibPackage::new("crypto/ed25519")
        .with_const("PublicKeySize", MaterializedValue::int(32))
        .with_builtin(ParameterizedValidatorBuiltin::new(
            "crypto/ed25519",
            "Valid",
            2,
            false,
            |args| {
                let message = require_bytes_or_str(args[0], "crypto/ed25519.Valid")?;
                let signature = require_bytes_or_str(args[1], "crypto/ed25519.Valid")?;
                Ok(Arc::new(ValidSignature {
                    message: message.into(),
                    signature: Signature::from_slice(signature).ok(),
                }))
            },
        ))
}

#[derive(Debug)]
struct ValidSignature {
    message: Box<[u8]>,
    signature: Option<Signature>,
}

impl ValidatorConstraint for ValidSignature {
    fn name(&self) -> &str {
        "crypto/ed25519.Valid"
    }

    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        let key = require_bytes_or_str(value, self.name())?
            .try_into()
            .map_err(|_| {
                ValidatorError::new(BottomKind::EvalError, "ed25519: publicKey must be 32 bytes")
            })?;
        if let Some(sig) = &self.signature
            && let Ok(public) = VerifyingKey::from_bytes(key)
            && public.verify_strict(&self.message, sig).is_ok()
        {
            return Ok(());
        }
        Err(ValidatorError::conflict("invalid Ed25519 signature"))
    }
}
