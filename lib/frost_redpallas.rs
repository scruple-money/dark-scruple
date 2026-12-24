//! FROST(Pallas, BLAKE2b-512): the ciphersuite of FROST for Orchard spend
//! authorization signatures ([ZIP 312]).
//!
//! Copied from `src/frost/redpallas.rs` of the Zcash Foundation's `reddsa`
//! 0.5.2 (MIT OR Apache-2.0, Copyright 2019-2021 Zcash Foundation), which
//! dropped it in 0.6. It is built on the `pasta_curves` that Orchard uses,
//! rather than on `reddsa`'s internals:
//! - H* is BLAKE2b-512, reduced to a Pallas scalar, as in `reddsa::hash`
//! - the generator is the basepoint of Orchard's `SpendAuthSig`
//! - `frost-core` uses `rand_core` 0.6, but `pasta_curves` uses 0.10, so
//!   scalars are sampled from 64 random bytes
//!
//! Only what the tests use is kept: the ciphersuite, and the conversion of
//! keys to an even y-coordinate, which Orchard's `ak` must have.
//!
//! [ZIP 312]: https://zips.z.cash/zip-0312
#![allow(non_snake_case)]

use std::collections::BTreeMap;

use frost_rerandomized::{
    RandomizedCiphersuite,
    frost_core::{
        self as frost, Ciphersuite, Field, FieldError, Group, GroupError,
    },
};
use pasta_curves::{
    group::{
        Group as _, GroupEncoding as _,
        ff::{Field as _, FromUniformBytes as _, PrimeField as _},
    },
    pallas,
};
use rand_core_06::{CryptoRng, RngCore};

/// The basepoint of Orchard's `SpendAuthSig`, as in `reddsa::orchard`.
/// Reproducible by `pallas::Point::hash_to_curve("z.cash:Orchard")(b"G")`.
const SPENDAUTHSIG_BASEPOINT_BYTES: [u8; 32] = [
    99, 201, 117, 184, 132, 114, 26, 141, 12, 161, 112, 123, 227, 12, 127, 12,
    95, 68, 95, 62, 124, 24, 141, 59, 6, 214, 241, 40, 179, 35, 85, 183,
];

/// H* of RedPallas, with a personalization: BLAKE2b-512, reduced to a scalar
fn hstar(personalization: &[u8; 16], m: &[u8]) -> pallas::Scalar {
    let hash = blake2b_simd::Params::new()
        .hash_length(64)
        .personal(personalization)
        .hash(m);
    pallas::Scalar::from_uniform_bytes(hash.as_array())
}

fn blake2b_512(personalization: &[u8; 16], m: &[u8]) -> [u8; 64] {
    *blake2b_simd::Params::new()
        .hash_length(64)
        .personal(personalization)
        .hash(m)
        .as_array()
}

/// An error of the FROST(Pallas, BLAKE2b-512) ciphersuite
pub type Error = frost::Error<PallasBlake2b512>;

/// The scalar field of FROST(Pallas, BLAKE2b-512)
#[derive(Clone, Copy)]
pub struct PallasScalarField;

impl Field for PallasScalarField {
    type Scalar = pallas::Scalar;

    type Serialization = [u8; 32];

    fn zero() -> Self::Scalar {
        Self::Scalar::ZERO
    }

    fn one() -> Self::Scalar {
        Self::Scalar::ONE
    }

    fn invert(scalar: &Self::Scalar) -> Result<Self::Scalar, FieldError> {
        // [`pallas::Scalar`]'s Eq/PartialEq does a constant-time comparison
        // using `ConstantTimeEq`
        if *scalar == <Self as Field>::zero() {
            Err(FieldError::InvalidZeroScalar)
        } else {
            Ok(Self::Scalar::invert(scalar).unwrap())
        }
    }

    fn random<R: RngCore + CryptoRng>(rng: &mut R) -> Self::Scalar {
        // Wide reduction, as in `ff`'s `random` for Pallas
        let mut bytes = [0; 64];
        rng.fill_bytes(&mut bytes);
        Self::Scalar::from_uniform_bytes(&bytes)
    }

    fn serialize(scalar: &Self::Scalar) -> Self::Serialization {
        // to_repr() endianess is implementation-specific, but this is OK since
        // it is specific to [`pallas::Scalar`] which uses little-endian and
        // that is what we want.
        scalar.to_repr()
    }

    fn little_endian_serialize(scalar: &Self::Scalar) -> Self::Serialization {
        Self::serialize(scalar)
    }

    fn deserialize(
        buf: &Self::Serialization,
    ) -> Result<Self::Scalar, FieldError> {
        Option::from(pallas::Scalar::from_repr(*buf))
            .ok_or(FieldError::MalformedScalar)
    }
}

/// The group of FROST(Pallas, BLAKE2b-512)
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PallasGroup;

impl Group for PallasGroup {
    type Field = PallasScalarField;

    type Element = pallas::Point;

    type Serialization = [u8; 32];

    fn cofactor() -> <Self::Field as Field>::Scalar {
        Self::Field::one()
    }

    fn identity() -> Self::Element {
        Self::Element::identity()
    }

    fn generator() -> Self::Element {
        pallas::Point::from_bytes(&SPENDAUTHSIG_BASEPOINT_BYTES).unwrap()
    }

    fn serialize(
        element: &Self::Element,
    ) -> Result<Self::Serialization, GroupError> {
        if *element == Self::identity() {
            return Err(GroupError::InvalidIdentityElement);
        }
        Ok(element.to_bytes())
    }

    fn deserialize(
        buf: &Self::Serialization,
    ) -> Result<Self::Element, GroupError> {
        match Option::<Self::Element>::from(Self::Element::from_bytes(buf)) {
            Some(point) if point == Self::identity() => {
                Err(GroupError::InvalidIdentityElement)
            }
            Some(point) => Ok(point),
            None => Err(GroupError::MalformedElement),
        }
    }
}

/// The FROST(Pallas, BLAKE2b-512) ciphersuite
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PallasBlake2b512;

impl Ciphersuite for PallasBlake2b512 {
    const ID: &'static str = "FROST(Pallas, BLAKE2b-512)";

    type Group = PallasGroup;

    type HashOutput = [u8; 64];

    type SignatureSerialization = [u8; 64];

    fn H1(m: &[u8]) -> <<Self::Group as Group>::Field as Field>::Scalar {
        hstar(b"FROST_RedPallasR", m)
    }

    /// The challenge, which is that of RedPallas, so that the signatures
    /// are RedPallas signatures
    fn H2(m: &[u8]) -> <<Self::Group as Group>::Field as Field>::Scalar {
        hstar(b"Zcash_RedPallasH", m)
    }

    fn H3(m: &[u8]) -> <<Self::Group as Group>::Field as Field>::Scalar {
        hstar(b"FROST_RedPallasN", m)
    }

    fn H4(m: &[u8]) -> Self::HashOutput {
        blake2b_512(b"FROST_RedPallasM", m)
    }

    fn H5(m: &[u8]) -> Self::HashOutput {
        blake2b_512(b"FROST_RedPallasC", m)
    }

    fn HDKG(
        m: &[u8],
    ) -> Option<<<Self::Group as Group>::Field as Field>::Scalar> {
        Some(hstar(b"FROST_RedPallasD", m))
    }

    fn HID(
        m: &[u8],
    ) -> Option<<<Self::Group as Group>::Field as Field>::Scalar> {
        Some(hstar(b"FROST_RedPallasI", m))
    }

    fn post_generate(
        secret_shares: BTreeMap<Identifier, keys::SecretShare>,
        public_key_package: keys::PublicKeyPackage,
    ) -> Result<
        (
            BTreeMap<Identifier, keys::SecretShare>,
            keys::PublicKeyPackage,
        ),
        Error,
    > {
        Ok(keys::into_even_y((secret_shares, public_key_package)))
    }

    fn post_dkg(
        key_package: keys::KeyPackage,
        public_key_package: keys::PublicKeyPackage,
    ) -> Result<(keys::KeyPackage, keys::PublicKeyPackage), Error> {
        use keys::EvenY as _;
        let is_even = public_key_package.has_even_y();
        Ok((
            key_package.into_even_y(Some(is_even)),
            public_key_package.into_even_y(Some(is_even)),
        ))
    }
}

impl RandomizedCiphersuite for PallasBlake2b512 {
    fn hash_randomizer(
        m: &[u8],
    ) -> Option<<<Self::Group as Group>::Field as Field>::Scalar> {
        Some(hstar(b"FROST_RedPallasA", m))
    }
}

type P = PallasBlake2b512;

/// A participant identifier
pub type Identifier = frost::Identifier<P>;

/// Generated by the coordinator of a signing, and sent to each signer
pub type SigningPackage = frost::SigningPackage<P>;

/// Keys, key generation, and key shares
pub mod keys {
    use super::*;

    pub type SecretShare = frost::keys::SecretShare<P>;
    pub type SigningShare = frost::keys::SigningShare<P>;
    pub type VerifyingShare = frost::keys::VerifyingShare<P>;
    pub type KeyPackage = frost::keys::KeyPackage<P>;
    pub type PublicKeyPackage = frost::keys::PublicKeyPackage<P>;
    pub type VerifiableSecretSharingCommitment =
        frost::keys::VerifiableSecretSharingCommitment<P>;
    pub type VerifyingKey = frost::VerifyingKey<P>;

    /// Distributed key generation
    pub use frost::keys::dkg;

    /// Ensures that the group public key has an even y-coordinate.
    ///
    /// In the [Zcash spec][1], Orchard spend authorizing keys (which are then
    /// ones where FROST applies) are generated so that their matching public
    /// keys have a even Y coordinate.
    ///
    /// This changes the private and public keys so that the public key has an
    /// even y-coordinate, by negating both keys if it is odd. This works even
    /// after Shamir secret sharing, in the individual signing and verifying
    /// shares, since it is linear.
    ///
    /// [1]: https://zips.z.cash/protocol/protocol.pdf#orchardkeycomponents
    pub trait EvenY {
        /// Whether the group public key has an even y-coordinate
        fn has_even_y(&self) -> bool;

        /// Convert so that the group public key has an even y-coordinate.
        /// `is_even` can be specified if evenness was already determined.
        fn into_even_y(self, is_even: Option<bool>) -> Self;
    }

    fn is_even(verifying_key: &VerifyingKey) -> bool {
        match verifying_key.serialize() {
            Ok(serialized) => serialized[31] & 0x80 == 0,
            // If serialization fails then it's the identity point, which has
            // even Y
            Err(_) => true,
        }
    }

    impl EvenY for PublicKeyPackage {
        fn has_even_y(&self) -> bool {
            is_even(self.verifying_key())
        }

        fn into_even_y(self, is_even: Option<bool>) -> Self {
            let is_even = is_even.unwrap_or_else(|| self.has_even_y());
            if is_even {
                return self;
            }
            let verifying_key =
                VerifyingKey::new(-self.verifying_key().to_element());
            let verifying_shares: BTreeMap<_, _> = self
                .verifying_shares()
                .iter()
                .map(|(i, vs)| (*i, VerifyingShare::new(-vs.to_element())))
                .collect();
            PublicKeyPackage::new(
                verifying_shares,
                verifying_key,
                self.min_signers(),
            )
        }
    }

    impl EvenY for SecretShare {
        fn has_even_y(&self) -> bool {
            let key_package: KeyPackage = self.clone().try_into().expect(
                "Should work; expected to be called in freshly generated \
                 SecretShares",
            );
            key_package.has_even_y()
        }

        fn into_even_y(self, is_even: Option<bool>) -> Self {
            let is_even = is_even.unwrap_or_else(|| self.has_even_y());
            if is_even {
                return self;
            }
            let signing_share =
                SigningShare::new(-self.signing_share().to_scalar());
            // Negate each coefficient commitment. Serialization roundtrip,
            // as in ZF's code, since frost-core does not negate commitments.
            let coefficients: Vec<_> = self
                .commitment()
                .coefficients()
                .iter()
                .map(|e| {
                    PallasGroup::serialize(&-e.value()).expect(
                        "none of the coefficient commitments are the identity",
                    )
                })
                .collect();
            let commitments =
                VerifiableSecretSharingCommitment::deserialize(coefficients)
                    .expect("Should work since they were just serialized");
            SecretShare::new(*self.identifier(), signing_share, commitments)
        }
    }

    impl EvenY for KeyPackage {
        fn has_even_y(&self) -> bool {
            is_even(self.verifying_key())
        }

        fn into_even_y(self, is_even: Option<bool>) -> Self {
            let is_even = is_even.unwrap_or_else(|| self.has_even_y());
            if is_even {
                return self;
            }
            KeyPackage::new(
                *self.identifier(),
                SigningShare::new(-self.signing_share().to_scalar()),
                VerifyingShare::new(-self.verifying_share().to_element()),
                VerifyingKey::new(-self.verifying_key().to_element()),
                *self.min_signers(),
            )
        }
    }

    /// Calls `into_even_y` on what key generation returns
    pub(super) fn into_even_y(
        (secret_shares, public_key_package): (
            BTreeMap<Identifier, SecretShare>,
            PublicKeyPackage,
        ),
    ) -> (BTreeMap<Identifier, SecretShare>, PublicKeyPackage) {
        let is_even = public_key_package.has_even_y();
        let public_key_package = public_key_package.into_even_y(Some(is_even));
        let secret_shares = secret_shares
            .into_iter()
            .map(|(i, s)| (i, s.into_even_y(Some(is_even))))
            .collect();
        (secret_shares, public_key_package)
    }
}

/// Round 1 of signing
pub mod round1 {
    use super::*;

    pub type SigningNonces = frost::round1::SigningNonces<P>;
    pub type SigningCommitments = frost::round1::SigningCommitments<P>;

    /// Generates the nonces of a signer for one signing, and their
    /// commitments, which are sent to the coordinator. Nonces must be used
    /// only once, or they leak the signer's share.
    pub fn commit<R>(
        secret: &keys::SigningShare,
        rng: &mut R,
    ) -> (SigningNonces, SigningCommitments)
    where
        R: CryptoRng + RngCore,
    {
        frost::round1::commit::<P, R>(secret, rng)
    }
}

/// Signing under a randomized key, such as Orchard's `rk`
pub mod rerandomized {
    use super::*;

    pub type Randomizer = frost_rerandomized::Randomizer<P>;
    pub type RandomizedParams = frost_rerandomized::RandomizedParams<P>;
    pub type SignatureShare = frost::round2::SignatureShare<P>;

    /// The signature share of one signer, under the key randomized by
    /// `randomizer`. Orchard chooses the randomizer `α` of each spend
    /// itself, so FROST cannot derive it from a seed, as
    /// `sign_with_randomizer_seed` would.
    pub fn sign(
        signing_package: &SigningPackage,
        signer_nonces: &round1::SigningNonces,
        key_package: &keys::KeyPackage,
        randomizer: Randomizer,
    ) -> Result<SignatureShare, Error> {
        #[allow(deprecated)]
        frost_rerandomized::sign(
            signing_package,
            signer_nonces,
            key_package,
            randomizer,
        )
    }

    /// Verifies the signature shares, and aggregates them into a signature
    /// under the randomized key
    pub fn aggregate(
        signing_package: &SigningPackage,
        signature_shares: &BTreeMap<Identifier, SignatureShare>,
        pubkeys: &keys::PublicKeyPackage,
        randomized_params: &RandomizedParams,
    ) -> Result<frost::Signature<P>, Error> {
        frost_rerandomized::aggregate::<P>(
            signing_package,
            signature_shares,
            pubkeys,
            randomized_params,
        )
    }
}

#[cfg(test)]
mod tests {
    use pasta_curves::arithmetic::CurveExt as _;
    use rand_core_06::OsRng;

    use super::*;

    /// The generator is Orchard's, as `reddsa` derives it
    #[test]
    fn generator() {
        let point = pallas::Point::hash_to_curve("z.cash:Orchard")(b"G");
        assert_eq!(PallasGroup::generator(), point);
    }

    /// Signatures of a 2-of-3 key that a dealer splits verify as RedPallas
    /// signatures, under the randomized key
    #[test]
    fn signatures_are_redpallas() {
        let (shares, public) = frost::keys::generate_with_dealer::<P, _>(
            3,
            2,
            frost::keys::IdentifierList::Default,
            &mut OsRng,
        )
        .unwrap();
        use keys::EvenY as _;
        assert!(public.has_even_y());
        let key_packages: Vec<keys::KeyPackage> = shares
            .into_values()
            .take(2)
            .map(|share| share.try_into().unwrap())
            .collect();
        let message = b"message";
        let randomizer = rerandomized::Randomizer::from_scalar(
            PallasScalarField::random(&mut OsRng),
        );
        let params = rerandomized::RandomizedParams::from_randomizer(
            public.verifying_key(),
            randomizer,
        );
        let commits: Vec<_> = key_packages
            .iter()
            .map(|key| round1::commit(key.signing_share(), &mut OsRng))
            .collect();
        let package = SigningPackage::new(
            key_packages
                .iter()
                .zip(&commits)
                .map(|(key, (_, commitments))| {
                    (*key.identifier(), *commitments)
                })
                .collect(),
            message,
        );
        let shares = key_packages
            .iter()
            .zip(&commits)
            .map(|(key, (nonces, _))| {
                let share =
                    rerandomized::sign(&package, nonces, key, randomizer)
                        .unwrap();
                (*key.identifier(), share)
            })
            .collect();
        let signature =
            rerandomized::aggregate(&package, &shares, &public, &params)
                .unwrap();
        let signature: [u8; 64] =
            signature.serialize().unwrap().try_into().unwrap();
        let rk: [u8; 32] = params
            .randomized_verifying_key()
            .serialize()
            .unwrap()
            .try_into()
            .unwrap();
        let rk =
            reddsa::VerificationKey::<reddsa::orchard::SpendAuth>::try_from(rk)
                .unwrap();
        rk.verify(message, &reddsa::Signature::from(signature))
            .unwrap();
        // and not under another message
        assert!(
            rk.verify(b"other", &reddsa::Signature::from(signature))
                .is_err()
        );
    }
}
