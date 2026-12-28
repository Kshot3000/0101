//! Making and checking proofs, with settings for 128 bits of proven security.

use p3_challenger::{HashChallenger, SerializingChallenger32};
use p3_commit::ExtensionMmcs;
use p3_dft::Radix2DitParallel;
use p3_field::{
    BasedVectorSpace, PrimeCharacteristicRing, coset::TwoAdicMultiplicativeCoset,
    extension::QuinticTrinomialExtensionField,
};
use p3_fri::{FriParameters, HidingFriPcs};
use p3_keccak::{Keccak256Hash, KeccakF, VECTOR_LEN};
use p3_merkle_tree::MerkleTreeHidingMmcs;
use p3_symmetric::{CompressionFunctionFromHasher, PaddingFreeSponge, SerializingHasher};
use p3_uni_stark::{
    AirLayout, OpeningShape, Proof, ProvenSecurity, StarkConfig, StarkSecurityParams, prove, verify,
};
use rand::{SeedableRng, rngs::StdRng};

use crate::{
    circuit::{PaymentAir, Public, ROWS, Spend, table},
    hash::F,
    note::Note,
};

/// Random questions come from a field of about 2^155 numbers.
type Challenge = QuinticTrinomialExtensionField<F>;
const CHALLENGE_BITS: usize = 154;

type Sponge = PaddingFreeSponge<KeccakF, 25, 17, 4>;
type Tree = MerkleTreeHidingMmcs<
    [F; VECTOR_LEN],
    [u64; VECTOR_LEN],
    SerializingHasher<Sponge>,
    CompressionFunctionFromHasher<Sponge, 2, 4>,
    StdRng,
    2,
    4,
    4,
>;
type ChallengeTree = ExtensionMmcs<F, Challenge, Tree>;
type Dft = Radix2DitParallel<F>;
type Commitments = HidingFriPcs<F, Dft, Tree, ChallengeTree, StdRng>;
type Challenger = SerializingChallenger32<F, HashChallenger<u8, Keccak256Hash, 32>>;
type Config = StarkConfig<Commitments, Challenge, Challenger>;

/// A trade between the time to make a proof and its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Each step up doubles the work and lowers the number of queries.
    pub log_blowup: usize,
    pub queries: usize,
    /// Work that a forger would have to repeat for each try, in bits.
    pub grinding: usize,
    /// The same before each other random question.
    pub small_grinding: usize,
    /// How much each round of the proof folds, in bits.
    pub log_folding: usize,
    pub cap_height: usize,
    pub log_final_length: usize,
}

impl Settings {
    pub const DEFAULT: Self = Self {
        log_blowup: 7,
        queries: 33,
        grinding: 20,
        small_grinding: 12,
        log_folding: 3,
        cap_height: 4,
        log_final_length: 6,
    };

    /// Far more than a proof with these settings needs.
    pub const MAX_PROOF: usize = 200_000;

    fn parameters<M>(&self, mmcs: M) -> FriParameters<M> {
        FriParameters {
            log_blowup: self.log_blowup,
            log_final_poly_len: self.log_final_length,
            max_log_arity: self.log_folding,
            num_queries: self.queries,
            batch_proof_of_work_bits: self.small_grinding,
            commit_proof_of_work_bits: self.small_grinding,
            query_proof_of_work_bits: self.grinding,
            mmcs,
        }
    }

    fn config(&self) -> Config {
        let mut system = rand::rng();
        let sponge = Sponge::new(KeccakF {});
        let tree = Tree::new(
            SerializingHasher::new(sponge),
            CompressionFunctionFromHasher::new(sponge),
            self.cap_height,
            StdRng::from_rng(&mut system),
        );
        let commitments = Commitments::new(
            Dft::default(),
            tree.clone(),
            self.parameters(ChallengeTree::new(tree)),
            <Challenge as BasedVectorSpace<F>>::DIMENSION,
            StdRng::from_rng(&mut system),
        );
        let start = b"0101 private payment prototype v1".to_vec();
        Config::new(commitments, Challenger::from_hasher(start, Keccak256Hash {}))
    }

    /// Bits of security against someone who makes up a proof, by proven bounds
    /// only. It counts the hashes as 128 bits.
    pub fn security_bits(&self) -> usize {
        let air = PaymentAir::default();
        let parameters = self.parameters(());
        let log_rows = ROWS.trailing_zeros() as usize;
        let security = StarkSecurityParams::from_air::<F, Challenge, _>(
            parameters.security_regime(),
            &air,
            AirLayout::from_air::<F>(&air),
            TwoAdicMultiplicativeCoset::new(F::ONE, log_rows).expect("a small table"),
            CHALLENGE_BITS,
            128,
            2,
            OpeningShape::hiding(<Challenge as BasedVectorSpace<F>>::DIMENSION),
            parameters.grinding_sites(),
        );
        // Hiding doubles the length of the table.
        ProvenSecurity::compute_from_proof(log_rows + 1, &security).security_bits()
    }

    pub fn prove(
        &self,
        spends: &[Spend; 2],
        notes: &[Note; 2],
        public: &Public,
    ) -> Option<Vec<u8>> {
        let table = table(spends, notes, public, self.log_blowup + 1)?;
        let air = PaymentAir::default();
        let proof = prove(&self.config(), &air, table, &public.values()).ok()?;
        Some(bincode::serialize(&proof).expect("a proof can be written"))
    }

    pub fn verify(&self, proof: &[u8], public: &Public) -> bool {
        if proof.len() > Self::MAX_PROOF {
            return false;
        }
        let proof = bincode::deserialize::<Proof<Config>>(proof).ok().filter(|decoded| {
            // Extra bytes after the proof would let anyone change the payment.
            bincode::serialized_size(decoded).is_ok_and(|size| size == proof.len() as u64)
        });
        proof.is_some_and(|proof| {
            // The table's length is part of the rules, not the prover's choice.
            proof.degree_bits == ROWS.trailing_zeros() as usize + 1
                && verify(&self.config(), &PaymentAir::default(), &proof, &public.values()).is_ok()
        })
    }
}
