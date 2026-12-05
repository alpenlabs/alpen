//! Simple counter type.

use crate::{
    BuilderError, Codec, CodecError, CodecResult, CompoundMember, DaBuilder, DaWrite, Decoder,
    Encoder,
};

/// Describes scheme for a counter value and the quantity that it can change by.
pub trait CounterScheme {
    /// The base value we're updating.
    type Base: Clone;

    /// The increment type.
    type Incr: Clone + Default + Codec;

    /// Returns if the increment is zero.
    fn is_zero(incr: &Self::Incr) -> bool;

    /// Updates the base value by the change.
    fn update(base: &mut Self::Base, incr: &Self::Incr);

    /// Compares two base values and returns the diff from `a` to `b`, in terms
    /// of an increment.
    ///
    /// Returns `None` if invalid or out of range.
    // TODO(STR-2148): should these be passed by ref?
    fn compare(a: Self::Base, b: Self::Base) -> Option<Self::Incr>;
}

#[derive(Copy, Clone, Debug, Default)]
pub enum DaCounter<S: CounterScheme> {
    /// Do not change the target.
    #[default]
    Unchanged,

    /// Change the target by T.
    ///
    /// It is malformed for this to be "zero".
    Changed(S::Incr),
}

impl<S: CounterScheme> DaCounter<S> {
    pub fn new_unchanged() -> Self {
        Self::Unchanged
    }

    pub fn is_changed(&self) -> bool {
        matches!(&self, Self::Changed(_))
    }

    /// Returns the value we're changing by, if it's being changed.
    pub fn diff(&self) -> Option<&S::Incr> {
        match self {
            Self::Unchanged => None,
            Self::Changed(v) => Some(v),
        }
    }
}

impl<S: CounterScheme> DaCounter<S> {
    pub fn new_changed(v: S::Incr) -> Self {
        if S::is_zero(&v) {
            Self::new_unchanged()
        } else {
            Self::Changed(v)
        }
    }

    pub fn set_diff(&mut self, d: S::Incr) {
        if S::is_zero(&d) {
            *self = Self::Unchanged;
        } else {
            *self = Self::Changed(d);
        }
    }

    /// If we're changing the value by "zero" then
    pub fn normalize(&mut self) {
        if let Self::Changed(v) = self
            && S::is_zero(v)
        {
            *self = Self::Unchanged
        }
    }
}

impl<S: CounterScheme> DaWrite for DaCounter<S> {
    type Target = S::Base;

    type Context = ();

    type Error = crate::DaError;

    fn is_default(&self) -> bool {
        // A zero change writes nothing, so it is the default too. This keeps
        // `is_default` in step with `encode_set` and `decode_set`, which both
        // treat a zero increment as `Unchanged`.
        !matches!(self, Self::Changed(d) if !S::is_zero(d))
    }

    fn apply(
        &self,
        target: &mut Self::Target,
        _context: &Self::Context,
    ) -> Result<(), Self::Error> {
        if let Self::Changed(v) = self {
            S::update(target, v);
        }
        Ok(())
    }
}

impl<S: CounterScheme> CompoundMember for DaCounter<S> {
    fn default() -> Self {
        Self::new_unchanged()
    }

    fn is_default(&self) -> bool {
        <Self as DaWrite>::is_default(self)
    }

    /// Reads a zero increment under a set bit as [`DaCounter::Unchanged`], as
    /// `v0.5.0-rc.2` did, although `encode_set` never writes one. The frozen
    /// V0 to V2 checkpoint programs accept that spelling, so rejecting it here
    /// would fail on payloads they prove (SECFND-912). Canonical form is
    /// checked by the V3 rules on the whole payload.
    fn decode_set(dec: &mut impl Decoder) -> CodecResult<Self> {
        Ok(Self::new_changed(<S::Incr as Codec>::decode(dec)?))
    }

    fn encode_set(&self, enc: &mut impl Encoder) -> CodecResult<()> {
        match self {
            // The compound writes `Unchanged` as a clear bit, never through here.
            DaCounter::Unchanged => Err(CodecError::InvalidVariant("counter")),
            // A hand-built `Changed(zero)` is the malformed value the variant's
            // doc names; refuse it so a zero increment is never written.
            DaCounter::Changed(d) if S::is_zero(d) => Err(CodecError::InvalidVariant("counter")),
            DaCounter::Changed(d) => d.encode(enc),
        }
    }
}

/// Builder for [`DaCounter`].
#[derive(Clone, Debug)]
pub struct DaCounterBuilder<S: CounterScheme> {
    original: S::Base,
    new: S::Base,
}

impl<S: CounterScheme> DaCounterBuilder<S>
where
    S::Base: Clone,
    S::Incr: Clone,
{
    /// Returns the new value currently being tracked.
    pub fn new_value(&self) -> &S::Base {
        &self.new
    }

    /// Updates the value, ensuring the diff is in-bounds.
    pub fn set(&mut self, v: S::Base) -> Result<(), BuilderError> {
        S::compare(self.original.clone(), v.clone()).ok_or(BuilderError::OutOfBoundsValue)?;
        self.new = v;
        Ok(())
    }

    /// Updates the value by adding an increment to it, ensuring it's in-bounds.
    pub fn add(&mut self, d: &S::Incr) -> Result<(), BuilderError> {
        let mut nv = self.new.clone();
        S::update(&mut nv, d);
        self.set(nv)
    }

    /// Sets the value without checking if the diff will be in-bounds.  This may
    /// trigger an error when building the final write if out of bounds by then.
    pub fn set_unchecked(&mut self, v: S::Base) {
        self.new = v;
    }

    fn compute_incr(&self) -> Option<S::Incr> {
        S::compare(self.original.clone(), self.new.clone())
    }
}

impl<S: CounterScheme> DaBuilder<S::Base> for DaCounterBuilder<S>
where
    S::Base: Clone,
{
    type Write = DaCounter<S>;

    fn from_source(t: S::Base) -> Self {
        Self {
            original: t.clone(),
            new: t,
        }
    }

    fn into_write(self) -> Result<Self::Write, BuilderError> {
        let d = self.compute_incr().ok_or(BuilderError::OutOfBoundsValue)?;
        Ok(if S::is_zero(&d) {
            DaCounter::new_unchanged()
        } else {
            DaCounter::new_changed(d)
        })
    }
}

// This does the addition directly, which may not allow for decrementing.
macro_rules! inst_direct_ctr_schemes {
    ( $( $name:ident ($basety:ident, $incrty:ident); )* ) => {
        $(
            #[derive(Copy, Clone, Debug, Default)]
            pub struct $name;

            impl $crate::CounterScheme for $name {
                type Base = $basety;
                type Incr = $incrty;

                fn is_zero(incr: &Self::Incr) -> bool {
                    *incr == 0
                }

                fn update(base: &mut Self::Base, incr: &Self::Incr) {
                    *base += (*incr as $basety);
                }

                fn compare(a: Self::Base, b: Self::Base) -> Option<Self::Incr> {
                    <$incrty>::try_from(<$basety>::checked_sub(b, a)?).ok()
                }
            }
        )*
    };
}

// This casts to a more general intermediate type before converting down to the target.
macro_rules! inst_via_ctr_schemes {
    ( $( $name:ident ($basety:ident, $incrty:ident; $viaty:ident); )* ) => {
        $(
            #[derive(Copy, Clone, Debug, Default)]
            pub struct $name;

            impl $crate::CounterScheme for $name {
                type Base = $basety;
                type Incr = $incrty;

                fn is_zero(incr: &Self::Incr) -> bool {
                    *incr == 0
                }

                fn update(base: &mut Self::Base, incr: &Self::Incr) {
                    // TODO(STR-2148): add more overflow checks here
                    *base = ((*base as $viaty) + (*incr as $viaty)) as $basety;
                }

                fn compare(a: Self::Base, b: Self::Base) -> Option<Self::Incr> {
                    let aa = <$viaty>::try_from(a).ok()?;
                    let bb = <$viaty>::try_from(b).ok()?;
                    <$incrty>::try_from(<$viaty>::checked_sub(bb, aa)?).ok()
                }
            }
        )*
    };
}

/// Counter schemes.
pub mod counter_schemes {
    inst_direct_ctr_schemes! {
        CtrU64ByU8(u64, u8);
        CtrU64ByU16(u64, u16);
        CtrU32ByU8(u32, u8);
        CtrU32ByU16(u32, u16);
        CtrI64ByI8(i64, i8);
        CtrI64ByI16(i64, i16);
    }

    inst_via_ctr_schemes! {
        CtrU64ByI8(u64, i8; i64);
        CtrU64ByI16(u64, i16; i64);
        CtrU32ByI8(u32, i8; i64);
        CtrU32ByI16(u32, i16; i64);
        CtrI32ByI8(i32, i8; i64);
        CtrI32ByI16(i32, i16; i64);
    }

    // ==================== Full-range u64 varint counter schemes ====================

    use crate::{SignedVarInt, UnsignedVarInt};

    /// Counter scheme for u64 base with unsigned varint increment (full u64 range).
    ///
    /// Supports increments from 0 to u64::MAX with compact LEB128 encoding.
    #[derive(Copy, Clone, Debug, Default)]
    pub struct CtrU64ByUnsignedVarInt;

    impl crate::CounterScheme for CtrU64ByUnsignedVarInt {
        type Base = u64;
        type Incr = UnsignedVarInt;

        fn is_zero(incr: &Self::Incr) -> bool {
            incr.is_zero()
        }

        fn update(base: &mut Self::Base, incr: &Self::Incr) {
            *base = base.saturating_add(incr.inner());
        }

        fn compare(a: Self::Base, b: Self::Base) -> Option<Self::Incr> {
            b.checked_sub(a).map(UnsignedVarInt::new)
        }
    }

    /// Counter scheme for u64 base with signed varint increment (full u64 magnitude range).
    ///
    /// Supports increments from -u64::MAX to +u64::MAX with compact encoding.
    #[derive(Copy, Clone, Debug, Default)]
    pub struct CtrU64BySignedVarInt;

    impl crate::CounterScheme for CtrU64BySignedVarInt {
        type Base = u64;
        type Incr = SignedVarInt;

        fn is_zero(incr: &Self::Incr) -> bool {
            incr.is_zero()
        }

        fn update(base: &mut Self::Base, incr: &Self::Incr) {
            if incr.is_positive() {
                *base = base.saturating_add(incr.magnitude());
            } else {
                *base = base.saturating_sub(incr.magnitude());
            }
        }

        fn compare(a: Self::Base, b: Self::Base) -> Option<Self::Incr> {
            Some(if b >= a {
                SignedVarInt::positive(b - a)
            } else {
                SignedVarInt::negative(a - b)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use strata_codec::BufDecoder;

    use super::{
        DaCounter, DaCounterBuilder,
        counter_schemes::{CtrU64ByI16, CtrU64BySignedVarInt, CtrU64ByUnsignedVarInt},
    };
    use crate::{
        CodecError, CompoundMember, ContextlessDaWrite, CounterScheme, DaBuilder, SignedVarInt,
        UnsignedVarInt, boundary_u64_strategy, decode_buf_exact, encode_to_vec,
    };

    fn signed_varint_strategy() -> impl Strategy<Value = SignedVarInt> {
        (
            prop_oneof![Just(true), Just(false)],
            boundary_u64_strategy(),
        )
            .prop_map(|(positive, magnitude)| SignedVarInt::new(positive, magnitude))
    }

    fn encode_set_counter<S: CounterScheme>(counter: &DaCounter<S>) -> Vec<u8> {
        let mut encoded = Vec::new();
        counter
            .encode_set(&mut encoded)
            .expect("test: encode counter via CompoundMember");
        encoded
    }

    #[test]
    fn test_counter_encode_set_refuses_a_hand_built_zero_change() {
        let mut buf = Vec::new();
        assert!(matches!(
            DaCounter::<CtrU64ByUnsignedVarInt>::Changed(UnsignedVarInt::ZERO).encode_set(&mut buf),
            Err(CodecError::InvalidVariant("counter"))
        ));
        assert!(matches!(
            DaCounter::<CtrU64BySignedVarInt>::Changed(SignedVarInt::ZERO).encode_set(&mut buf),
            Err(CodecError::InvalidVariant("counter"))
        ));
        assert!(matches!(
            DaCounter::<CtrU64ByI16>::Changed(0).encode_set(&mut buf),
            Err(CodecError::InvalidVariant("counter"))
        ));
        assert!(buf.is_empty());
    }

    #[test]
    fn test_counter_hand_built_zero_change_is_default() {
        use crate::DaWrite;
        assert!(DaWrite::is_default(
            &DaCounter::<CtrU64ByUnsignedVarInt>::Changed(UnsignedVarInt::ZERO)
        ));
        assert!(DaWrite::is_default(
            &DaCounter::<CtrU64BySignedVarInt>::Changed(SignedVarInt::ZERO)
        ));
        assert!(DaWrite::is_default(&DaCounter::<CtrU64ByI16>::Changed(0)));
        assert!(CompoundMember::is_default(
            &DaCounter::<CtrU64ByI16>::Changed(0)
        ));
        assert!(!DaWrite::is_default(&DaCounter::<CtrU64ByI16>::Changed(1)));
        assert!(DaWrite::is_default(
            &DaCounter::<CtrU64ByI16>::new_unchanged()
        ));
    }

    #[test]
    fn test_counter_decode_set_reads_a_zero_increment_as_unchanged() {
        // `encode_set` never writes a zero increment under a set bit, but the
        // `v0.5.0-rc.2` decoder read one as `Unchanged`, and so does this one.
        let mut dec = BufDecoder::new(&[0x00]);
        let decoded = DaCounter::<CtrU64ByUnsignedVarInt>::decode_set(&mut dec).unwrap();
        assert_eq!(decoded.diff(), None);
        assert_eq!(dec.remaining(), 0);

        // A negative zero is a zero increment too.
        for bytes in [[0x00], [0x40]] {
            let mut dec = BufDecoder::new(&bytes);
            let decoded = DaCounter::<CtrU64BySignedVarInt>::decode_set(&mut dec).unwrap();
            assert_eq!(decoded.diff(), None, "{bytes:02x?}");
            assert_eq!(dec.remaining(), 0);
        }

        let mut dec = BufDecoder::new(&[0x00, 0x00]);
        let decoded = DaCounter::<CtrU64ByI16>::decode_set(&mut dec).unwrap();
        assert_eq!(decoded.diff(), None);
        assert_eq!(dec.remaining(), 0);
    }

    #[test]
    fn test_counter_simple() {
        let ctr1 = DaCounter::<CtrU64ByI16>::new_unchanged();
        let ctr2 = DaCounter::<CtrU64ByI16>::new_changed(1);
        let ctr3 = DaCounter::<CtrU64ByI16>::new_changed(-3);

        let mut v = 32;

        ctr1.apply(&mut v).unwrap();
        assert_eq!(v, 32);

        ctr2.apply(&mut v).unwrap();
        assert_eq!(v, 33);

        ctr3.apply(&mut v).unwrap();
        assert_eq!(v, 30);
    }

    // ==================== Full-range varint counter scheme tests ====================

    #[test]
    fn test_counter_unsigned_full_range() {
        let incr = UnsignedVarInt::new(u64::MAX);
        let mut base = 0u64;
        CtrU64ByUnsignedVarInt::update(&mut base, &incr);
        assert_eq!(base, u64::MAX);
    }

    #[test]
    fn test_counter_unsigned_compare() {
        let incr = CtrU64ByUnsignedVarInt::compare(100, 200).unwrap();
        assert_eq!(incr.inner(), 100);

        // Cannot represent negative diff
        assert!(CtrU64ByUnsignedVarInt::compare(200, 100).is_none());
    }

    #[test]
    fn test_counter_unsigned_da_counter_roundtrip() {
        let incr = UnsignedVarInt::new(42);
        let ctr = DaCounter::<CtrU64ByUnsignedVarInt>::new_changed(incr);

        let mut v = 100u64;
        ctr.apply(&mut v).unwrap();
        assert_eq!(v, 142);
    }

    #[test]
    fn test_counter_signed_full_range() {
        // Increment to max
        let mut base = 0u64;
        let incr = SignedVarInt::positive(u64::MAX);
        CtrU64BySignedVarInt::update(&mut base, &incr);
        assert_eq!(base, u64::MAX);

        // Decrement back to zero
        let incr = SignedVarInt::negative(u64::MAX);
        CtrU64BySignedVarInt::update(&mut base, &incr);
        assert_eq!(base, 0);
    }

    #[test]
    fn test_counter_signed_compare() {
        // Positive diff
        let incr = CtrU64BySignedVarInt::compare(100, 200).unwrap();
        assert!(incr.is_positive());
        assert_eq!(incr.magnitude(), 100);

        // Negative diff
        let incr = CtrU64BySignedVarInt::compare(200, 100).unwrap();
        assert!(incr.is_negative());
        assert_eq!(incr.magnitude(), 100);

        // No change
        let incr = CtrU64BySignedVarInt::compare(100, 100).unwrap();
        assert!(incr.is_zero());
    }

    #[test]
    fn test_counter_signed_da_counter_apply() {
        let incr = SignedVarInt::positive(42);
        let ctr = DaCounter::<CtrU64BySignedVarInt>::new_changed(incr);
        let mut v = 100u64;
        ctr.apply(&mut v).unwrap();
        assert_eq!(v, 142);

        let incr = SignedVarInt::negative(30);
        let ctr = DaCounter::<CtrU64BySignedVarInt>::new_changed(incr);
        ctr.apply(&mut v).unwrap();
        assert_eq!(v, 112);
    }

    #[test]
    fn test_counter_signed_saturation() {
        let incr = SignedVarInt::negative(100);
        let ctr = DaCounter::<CtrU64BySignedVarInt>::new_changed(incr);
        let mut v = 50u64;
        ctr.apply(&mut v).unwrap();
        assert_eq!(v, 0); // Saturates at 0
    }

    #[test]
    fn test_counter_signed_incr_encoding_roundtrip() {
        // Test encoding the increment type directly (full u64 range)
        let incr = SignedVarInt::positive(1_000_000_000_000u64);
        let encoded = encode_to_vec(&incr).unwrap();
        let decoded: SignedVarInt = decode_buf_exact(&encoded).unwrap();
        assert!(decoded.is_positive());
        assert_eq!(decoded.magnitude(), 1_000_000_000_000u64);

        // Verify DaCounter wrapping works correctly
        let ctr = DaCounter::<CtrU64BySignedVarInt>::new_changed(incr);
        assert!(ctr.is_changed());
        let d = ctr.diff().unwrap();
        assert!(d.is_positive());
        assert_eq!(d.magnitude(), 1_000_000_000_000u64);
    }

    proptest! {
        #[test]
        fn proptest_counter_new_changed_normalizes_signed_zero(positive in any::<bool>()) {
            let counter = DaCounter::<CtrU64BySignedVarInt>::new_changed(SignedVarInt::new(positive, 0));

            prop_assert!(!counter.is_changed());
            prop_assert_eq!(counter.diff(), None);
        }

        #[test]
        fn proptest_counter_new_changed_normalizes_unsigned_zero(base in any::<u64>()) {
            let mut counter = DaCounter::<CtrU64ByUnsignedVarInt>::new_changed(UnsignedVarInt::ZERO);
            counter.set_diff(UnsignedVarInt::new(base.saturating_sub(base)));

            prop_assert!(!counter.is_changed());
            prop_assert_eq!(counter.diff(), None);
        }

        #[test]
        fn proptest_counter_signed_compound_member_roundtrip(incr in signed_varint_strategy()) {
            prop_assume!(!incr.is_zero());
            let counter = DaCounter::<CtrU64BySignedVarInt>::new_changed(incr);

            let encoded = encode_set_counter(&counter);
            let mut decoder = BufDecoder::new(&encoded);
            let decoded = DaCounter::<CtrU64BySignedVarInt>::decode_set(&mut decoder)
                .expect("test: decode counter via CompoundMember");

            prop_assert_eq!(
                decoded.diff().copied().map(|diff| (diff.is_positive(), diff.magnitude())),
                counter.diff().copied().map(|diff| (diff.is_positive(), diff.magnitude()))
            );
        }

        #[test]
        fn proptest_counter_unsigned_compound_member_roundtrip(incr in boundary_u64_strategy()) {
            prop_assume!(incr != 0);
            let counter = DaCounter::<CtrU64ByUnsignedVarInt>::new_changed(UnsignedVarInt::new(incr));

            let encoded = encode_set_counter(&counter);
            let mut decoder = BufDecoder::new(&encoded);
            let decoded = DaCounter::<CtrU64ByUnsignedVarInt>::decode_set(&mut decoder)
                .expect("test: decode counter via CompoundMember");

            prop_assert_eq!(
                decoded.diff().copied().map(UnsignedVarInt::inner),
                counter.diff().copied().map(UnsignedVarInt::inner)
            );
        }

        #[test]
        fn proptest_counter_signed_compare_apply_reconstructs_target(
            original in boundary_u64_strategy(),
            next in boundary_u64_strategy(),
        ) {
            let incr = CtrU64BySignedVarInt::compare(original, next)
                .expect("test: signed scheme compare is total");
            let counter = DaCounter::<CtrU64BySignedVarInt>::new_changed(incr);
            let mut applied = original;

            counter.apply(&mut applied).expect("test: apply signed counter");

            prop_assert_eq!(applied, next);
        }

        #[test]
        fn proptest_counter_unsigned_compare_apply_reconstructs_target(
            original in boundary_u64_strategy(),
            next in boundary_u64_strategy(),
        ) {
            if next < original {
                prop_assert!(CtrU64ByUnsignedVarInt::compare(original, next).is_none());
            } else {
                let incr = CtrU64ByUnsignedVarInt::compare(original, next)
                    .expect("test: non-decreasing pair must produce an increment");
                let counter = DaCounter::<CtrU64ByUnsignedVarInt>::new_changed(incr);
                let mut applied = original;

                counter.apply(&mut applied).expect("test: apply unsigned counter");

                prop_assert_eq!(applied, next);
            }
        }

        #[test]
        fn proptest_counter_signed_saturation_matches_update(
            base in boundary_u64_strategy(),
            incr in signed_varint_strategy(),
        ) {
            let counter = DaCounter::<CtrU64BySignedVarInt>::new_changed(incr);
            let mut applied = base;
            counter.apply(&mut applied).expect("test: apply signed counter");

            let expected = if incr.is_positive() {
                base.saturating_add(incr.magnitude())
            } else {
                base.saturating_sub(incr.magnitude())
            };

            prop_assert_eq!(applied, expected);
        }

        #[test]
        fn proptest_counter_unsigned_saturation_matches_update(
            base in boundary_u64_strategy(),
            incr in boundary_u64_strategy(),
        ) {
            let counter = DaCounter::<CtrU64ByUnsignedVarInt>::new_changed(UnsignedVarInt::new(incr));
            let mut applied = base;
            counter.apply(&mut applied).expect("test: apply unsigned counter");

            prop_assert_eq!(applied, base.saturating_add(incr));
        }

        #[test]
        fn proptest_counter_builder_signed_roundtrip(
            original in boundary_u64_strategy(),
            next in boundary_u64_strategy(),
        ) {
            let mut builder = DaCounterBuilder::<CtrU64BySignedVarInt>::from_source(original);
            builder.set(next).expect("test: signed builder set");

            let counter = builder.into_write().expect("test: build signed counter");
            let mut applied = original;
            counter.apply(&mut applied).expect("test: apply built counter");

            prop_assert_eq!(applied, next);
            prop_assert_eq!(counter.is_changed(), original != next);
        }

        #[test]
        fn proptest_counter_builder_unsigned_respects_bounds(
            original in boundary_u64_strategy(),
            next in boundary_u64_strategy(),
        ) {
            let mut builder = DaCounterBuilder::<CtrU64ByUnsignedVarInt>::from_source(original);
            let set_result = builder.set(next);

            if next < original {
                prop_assert!(set_result.is_err());
            } else {
                set_result.expect("test: unsigned builder set");
                let counter = builder.into_write().expect("test: build unsigned counter");
                let mut applied = original;
                counter.apply(&mut applied).expect("test: apply built counter");

                prop_assert_eq!(applied, next);
            }
        }
    }
}
