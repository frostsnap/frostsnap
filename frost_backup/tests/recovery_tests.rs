mod common;

use frost_backup::{recovery, schnorr_fun_shim, schnorr_fun_shim::ShareImage, ShareBackup};
use rand::{rngs::StdRng, SeedableRng};
use secp256kfun::prelude::*;

const TEST_FINGERPRINT: schnorr_fun::frost::Fingerprint = schnorr_fun::frost::Fingerprint {
    bits_per_coeff: 10,
    max_bits_total: 20,
    tag: "test",
};

#[test]
fn test_recover_secret() {
    // Generate a test secret
    let secret = s!(42);

    // 🎲 deterministic for testing since some checksums only work probabilistically
    let mut rng = StdRng::seed_from_u64(42);
    let (shares, _) = ShareBackup::generate_shares(secret, 2, 3, TEST_FINGERPRINT, &mut rng);

    // Test recovery with exact threshold
    let recovered =
        recovery::recover_secret(&shares[0..2], TEST_FINGERPRINT).expect("Recovery should succeed");
    assert_eq!(recovered.secret.public(), secret.public());

    // Test recovery with more than threshold
    let recovered =
        recovery::recover_secret(&shares, TEST_FINGERPRINT).expect("Recovery should succeed");
    assert_eq!(recovered.secret.public(), secret.public());

    // Test with wrong fingerprint (should fail)
    let wrong_fingerprint = schnorr_fun::frost::Fingerprint {
        bits_per_coeff: 10,
        max_bits_total: 20,
        tag: "wrong",
    };
    assert!(recovery::recover_secret(&shares[0..2], wrong_fingerprint).is_err());

    // Test with single share (should fail)
    assert!(recovery::recover_secret(&shares[0..1], TEST_FINGERPRINT).is_err());

    // Test with no shares
    assert!(recovery::recover_secret(&[], TEST_FINGERPRINT).is_err());
}

#[test]
fn test_find_valid_subset() {
    // Tests the basic functionality of find_valid_subset:
    // - Can find valid subsets when given all shares
    // - Can find valid subsets with exactly threshold shares
    // - Correctly rejects shares with wrong fingerprint
    // - Correctly handles edge cases (single share, empty slice)

    // Generate a test secret
    let secret = s!(42);

    // Generate shares (threshold=2, n=4)
    let mut rng = rand::thread_rng();
    let (shares, shared_key) =
        ShareBackup::generate_shares(secret, 2, 4, TEST_FINGERPRINT, &mut rng);

    // Get share images
    let images: Vec<ShareImage> = shares.iter().map(|s| s.share_image()).collect();

    // Test with all shares
    let result = recovery::find_valid_subset(&images, TEST_FINGERPRINT, None);
    assert!(result.is_some());
    let found = result.unwrap();
    assert!(found.compatible.len() >= 2);
    assert_eq!(found.shared_key.public_key(), shared_key.public_key());

    // Test with minimum threshold shares
    let result = recovery::find_valid_subset(&images[0..2], TEST_FINGERPRINT, None);
    assert!(result.is_some());

    // Test with wrong fingerprint
    let wrong_fingerprint = schnorr_fun::frost::Fingerprint {
        bits_per_coeff: 10,
        max_bits_total: 20,
        tag: "wrong",
    };
    let result = recovery::find_valid_subset(&images, wrong_fingerprint, None);
    assert!(result.is_none());

    // Test with single share (should fail)
    let result = recovery::find_valid_subset(&images[0..1], TEST_FINGERPRINT, None);
    assert!(result.is_none());

    // Test with empty slice
    let result = recovery::find_valid_subset(&[], TEST_FINGERPRINT, None);
    assert!(result.is_none());
}

#[test]
fn test_find_valid_subset_with_conflicting_indices() {
    // Tests that find_valid_subset can handle shares from two different sharings
    // of the SAME secret. Even though both sharings are valid, shares from different
    // sharings shouldn't be mixed together.
    //
    // This simulates a scenario where someone might generate shares multiple times for
    // the same secret (e.g., to change the threshold or number of shares) and accidentally
    // mix shares from the old and new sharings.

    // Use the same secret for both sharings
    let secret = s!(42);

    // Generate first set of shares (threshold=3, n=5)
    let mut rng = rand::thread_rng();
    let (shares1, _shared_key1) =
        ShareBackup::generate_shares(secret, 3, 5, TEST_FINGERPRINT, &mut rng);

    // Generate second set of shares from the SAME secret (but different polynomial)
    let (shares2, _shared_key2) =
        ShareBackup::generate_shares(secret, 3, 5, TEST_FINGERPRINT, &mut rng);

    // Create share images from the first sharing
    let mut images: Vec<ShareImage> = shares1.iter().map(|s| s.share_image()).collect();

    // Add a share from the second sharing at index 2 (same as shares1[1])
    // This creates a conflict: two different shares both claiming to be at index 2
    // Even though both are valid shares of the same secret, they're from different polynomials
    images.push(shares2[1].share_image());

    // Test discovery - should find valid subset from one of the sharings
    let result = recovery::find_valid_subset(&images, TEST_FINGERPRINT, None);
    assert!(result.is_some());

    let found = result.unwrap();
    // Should have at least threshold shares
    assert!(found.compatible.len() >= 3);

    // The found key should match the same secret (both sharings have the same secret)
    assert_eq!(found.shared_key.public_key(), g!(secret * G).normalize());

    // Verify that the found shares can successfully recover the secret
    // This implicitly verifies they're all from the same sharing (not mixed)
    // because mixed shares wouldn't be able to recover the secret

    // Count how many shares came from each sharing
    let from_shares1 = found
        .compatible
        .iter()
        .filter(|img| shares1.iter().any(|s| s.share_image() == (**img).into()))
        .count();
    let from_shares2 = found
        .compatible
        .iter()
        .filter(|img| shares2.iter().any(|s| s.share_image() == (**img).into()))
        .count();

    // All shares should come from one sharing or the other, not mixed
    assert!(
        from_shares1 == 0 || from_shares2 == 0,
        "Found shares should all be from the same sharing, but got {} from first and {} from second",
        from_shares1, from_shares2
    );
}

#[test]
fn test_find_valid_subset_mixed_different_secrets() {
    // Tests that find_valid_subset can handle shares from different secrets
    // mixed together. The algorithm should reject invalid combinations and find only
    // the shares that belong to the same secret sharing.
    //
    // This simulates a scenario where someone might accidentally mix shares from
    // completely different secrets (e.g., mixing up shares from different wallets).

    // Test case where we have shares from different secrets mixed together
    let secret1 = s!(42);
    let secret2 = s!(123);

    let mut rng = rand::thread_rng();
    let (shares1, _) = ShareBackup::generate_shares(secret1, 2, 3, TEST_FINGERPRINT, &mut rng);
    let (shares2, _) = ShareBackup::generate_shares(secret2, 2, 3, TEST_FINGERPRINT, &mut rng);

    // Mix shares from both sharings
    let mixed_images = vec![
        shares1[0].share_image(),
        shares1[1].share_image(),
        shares2[0].share_image(),
        shares2[1].share_image(),
    ];

    // Should find a valid subset (from one of the sharings)
    let result = recovery::find_valid_subset(&mixed_images, TEST_FINGERPRINT, None);
    assert!(result.is_some());

    let found = result.unwrap();
    assert!(found.compatible.len() >= 2);

    // The found key should correspond to either secret1 or secret2
    let secret1_key = g!(secret1 * G).normalize();
    let secret2_key = g!(secret2 * G).normalize();
    let found_key = found.shared_key.public_key();
    assert!(
        found_key == secret1_key || found_key == secret2_key,
        "Found key should match one of the original secrets"
    );
}

#[test]
fn test_recover_secret_fuzzy() {
    // Tests that recover_secret_fuzzy can automatically find valid shares from a mixed collection

    // Generate shares from two different secrets
    let secret1 = s!(1337);
    let secret2 = s!(9999);

    let mut rng = rand::thread_rng();
    let (shares1, _) = ShareBackup::generate_shares(secret1, 2, 3, TEST_FINGERPRINT, &mut rng);
    let (shares2, _) = ShareBackup::generate_shares(secret2, 2, 3, TEST_FINGERPRINT, &mut rng);

    // Mix shares from both sharings
    let mut mixed_shares = vec![
        shares1[0].clone(),
        shares1[1].clone(),
        shares2[0].clone(),
        shares2[1].clone(),
    ];

    // Add some duplicates
    mixed_shares.push(shares1[0].clone());
    mixed_shares.push(shares2[1].clone());

    // Try fuzzy recovery - should find one valid set
    let result = recovery::recover_secret_fuzzy(&mixed_shares, TEST_FINGERPRINT, None);
    assert!(result.is_some());

    let recovered = result.unwrap();
    assert_eq!(recovered.compatible_shares.len(), 2); // Should use exactly threshold shares

    // The recovered secret should match one of the originals
    assert!(
        recovered.secret == secret1 || recovered.secret == secret2,
        "Recovered secret should match one of the original secrets"
    );

    // Verify the shared key matches the shares used
    let share_images: Vec<_> = recovered
        .compatible_shares
        .iter()
        .map(|s| s.share_image())
        .collect();
    let reconstructed_key = schnorr_fun_shim::shared_key_from_share_images(share_images);
    assert_eq!(
        reconstructed_key.public_key(),
        recovered.shared_key.public_key()
    );
}

#[test]
fn test_recover_secret_fuzzy_no_valid_shares() {
    // Test that recover_secret_fuzzy returns None when no valid subset exists

    let secret = s!(42);
    let mut rng = rand::thread_rng();
    let (shares, _) = ShareBackup::generate_shares(secret, 3, 5, TEST_FINGERPRINT, &mut rng);

    // Only provide 2 shares when threshold is 3
    let insufficient_shares = vec![shares[0].clone(), shares[1].clone()];

    let result = recovery::recover_secret_fuzzy(&insufficient_shares, TEST_FINGERPRINT, None);
    assert!(result.is_none());
}

#[test]
fn test_find_valid_subset_threshold_one() {
    // Test that 1-of-1 shares work correctly when threshold is known
    let secret = s!(42);
    let mut rng = rand::thread_rng();
    let (shares, shared_key) =
        ShareBackup::generate_shares(secret, 1, 3, TEST_FINGERPRINT, &mut rng);

    let share_images: Vec<ShareImage> = shares.iter().map(|s| s.share_image()).collect();

    let result = recovery::find_valid_subset(&share_images, TEST_FINGERPRINT, Some(1));
    assert!(
        result.is_some(),
        "Should be able to recover with 1-of-1 share when threshold is known"
    );

    let found = result.unwrap();
    assert!(found.includes_full_secret_backup);
    assert!(found.compatible.is_empty());
    assert_eq!(found.shared_key, shared_key);
}

#[test]
fn test_find_valid_subset_threshold_validation() {
    // Test that find_valid_subset strictly validates threshold when specified.
    //
    // Use TEST_SHARES_2_OF_3 which are from a 2-of-3 wallet (threshold=2, poly length=2)
    // but specify known_threshold=3. This should be rejected.

    use crate::common::{TEST_SHARES_1_OF_1, TEST_SHARES_2_OF_3, TEST_SHARES_3_OF_5};

    // Parse all 3 test shares from 2-of-3 wallet
    let shares_2_of_3: Vec<ShareBackup> = TEST_SHARES_2_OF_3
        .iter()
        .map(|s| s.parse().expect("Should parse test share"))
        .collect();

    // Extract share images
    let share_images_2_of_3: Vec<_> = shares_2_of_3.iter().map(|s| s.share_image()).collect();

    // Try to find valid subset with known_threshold=3
    // These shares are from a threshold-2 wallet, so this should return None
    let result =
        recovery::find_valid_subset(&share_images_2_of_3, frost_backup::FINGERPRINT, Some(3));

    assert!(
        result.is_none(),
        "Should reject shares when discovered threshold (2) doesn't match specified threshold (3)"
    );

    // But it should succeed with the correct threshold
    let result =
        recovery::find_valid_subset(&share_images_2_of_3, frost_backup::FINGERPRINT, Some(2));
    assert!(
        result.is_some(),
        "Should accept shares when threshold matches"
    );

    // Now test with threshold-3 shares
    let shares_3_of_5: Vec<ShareBackup> = TEST_SHARES_3_OF_5
        .iter()
        .map(|s| s.parse().expect("Should parse test share"))
        .collect();

    // Test with only 2 shares from threshold-3 wallet - should fail
    let share_images_insufficient: Vec<_> = shares_3_of_5[0..2]
        .iter()
        .map(|s| s.share_image())
        .collect();
    let result = recovery::find_valid_subset(
        &share_images_insufficient,
        frost_backup::FINGERPRINT,
        Some(3),
    );
    assert!(
        result.is_none(),
        "Should fail with only 2 shares when threshold is 3"
    );

    // Test with exactly 3 shares from threshold-3 wallet - should succeed
    let share_images_exact: Vec<_> = shares_3_of_5[0..3]
        .iter()
        .map(|s| s.share_image())
        .collect();
    let result =
        recovery::find_valid_subset(&share_images_exact, frost_backup::FINGERPRINT, Some(3));
    assert!(
        result.is_some(),
        "Should succeed with exactly 3 shares when threshold is 3"
    );

    // Test with all 5 shares from threshold-3 wallet - should succeed
    let share_images_all: Vec<_> = shares_3_of_5.iter().map(|s| s.share_image()).collect();
    let result = recovery::find_valid_subset(&share_images_all, frost_backup::FINGERPRINT, Some(3));
    assert!(
        result.is_some(),
        "Should succeed with all 5 shares when threshold is 3"
    );

    // Test adding threshold-1 share to the mix - should still succeed (finds threshold-3 subset)
    let share_1_of_1: ShareBackup = TEST_SHARES_1_OF_1[0]
        .parse()
        .expect("Should parse test share");
    let mut share_images_mixed = share_images_all.clone();
    share_images_mixed.push(share_1_of_1.share_image());

    let result =
        recovery::find_valid_subset(&share_images_mixed, frost_backup::FINGERPRINT, Some(3));
    assert!(
        result.is_some(),
        "Should succeed finding threshold-3 subset even with threshold-1 share mixed in"
    );
}

fn full_secret_backup(secret: Scalar, rng: &mut StdRng) -> ShareBackup {
    let (backups, _) = ShareBackup::generate_shares(secret, 1, 1, TEST_FINGERPRINT, rng);
    assert!(backups[0].index().is_zero());
    backups[0].clone()
}

fn images(backups: &[ShareBackup]) -> Vec<ShareImage> {
    backups.iter().map(ShareBackup::share_image).collect()
}

#[test]
fn zero_alone() {
    let mut rng = StdRng::seed_from_u64(0);
    let secret = s!(42);
    let zero = full_secret_backup(secret, &mut rng);

    for backups in [vec![zero.clone()], vec![zero.clone(), zero.clone()]] {
        for threshold in [None, Some(1)] {
            let found = recovery::find_valid_subset(&images(&backups), TEST_FINGERPRINT, threshold)
                .unwrap();
            assert_eq!(found.shared_key.public_key(), g!(secret * G).normalize());
            assert!(found.includes_full_secret_backup);
            assert!(found.compatible.is_empty());

            let recovered =
                recovery::recover_secret_fuzzy(&backups, TEST_FINGERPRINT, threshold).unwrap();
            assert_eq!(recovered.secret, secret);
            assert_eq!(recovered.full_secret_backup, Some(zero.clone()));
            assert!(recovered.compatible_shares.is_empty());

            let recovered = recovery::recover_secret(&backups, TEST_FINGERPRINT).unwrap();
            assert_eq!(recovered.secret, secret);
            assert_eq!(recovered.full_secret_backup, Some(zero.clone()));
        }
    }
}

#[test]
fn zero_with_wrong_threshold() {
    let mut rng = StdRng::seed_from_u64(0);
    let zero = full_secret_backup(s!(42), &mut rng);
    assert!(recovery::recover_secret_fuzzy(&[zero], TEST_FINGERPRINT, Some(2)).is_none());
}

#[test]
fn oversized_threshold() {
    let mut rng = StdRng::seed_from_u64(0);
    let zero = full_secret_backup(s!(42), &mut rng);
    assert!(recovery::find_valid_subset(&[], TEST_FINGERPRINT, Some(usize::MAX)).is_none());
    assert!(recovery::recover_secret_fuzzy(&[zero], TEST_FINGERPRINT, Some(usize::MAX)).is_none());
}

#[test]
fn corrupted_zero_is_refused_on_decode() {
    let mut rng = StdRng::seed_from_u64(0);
    let zero = full_secret_backup(s!(42), &mut rng);
    let mut word_indices = zero.to_word_indices();
    // Flip a poly checksum bit, then fix up the words checksum so only the
    // poly checksum is wrong
    word_indices[23] ^= 1;
    let words = word_indices.map(|i| frost_backup::bip39_words::BIP39_WORDS[i as usize]);
    let refused = (0..1 << 11).all(|words_checksum: usize| {
        let mut words = words;
        words[24] = frost_backup::bip39_words::BIP39_WORDS[words_checksum];
        ShareBackup::from_words(0, words).is_err()
    });
    assert!(refused);
}

#[test]
fn zero_and_one_of_a_one_of_one_key() {
    let mut rng = StdRng::seed_from_u64(0);
    let secret = s!(42);
    let (zeros, shared_key) =
        ShareBackup::generate_shares(secret, 1, 1, TEST_FINGERPRINT, &mut rng);
    let one = ShareBackup::from_secret_share_and_shared_key(
        schnorr_fun::frost::SecretShare {
            index: s!(1).public(),
            share: secret.mark_zero(),
        },
        &shared_key,
    );
    let backups = [zeros[0].clone(), one.clone()];

    let recovered = recovery::recover_secret_fuzzy(&backups, TEST_FINGERPRINT, None).unwrap();
    assert_eq!(recovered.secret, secret);
    assert_eq!(recovered.full_secret_backup, Some(zeros[0].clone()));
    assert_eq!(recovered.compatible_shares, vec![one.clone()]);

    let found = recovery::find_valid_subset(&images(&backups), TEST_FINGERPRINT, None).unwrap();
    assert!(found.includes_full_secret_backup);
    assert_eq!(
        found.compatible.into_iter().collect::<Vec<_>>(),
        vec![one.share_image().non_zero().unwrap()]
    );
}

#[test]
fn two_of_three_and_zero_of_the_same_secret() {
    let mut rng = StdRng::seed_from_u64(0);
    let secret = s!(42);
    let (shares, shared_key) =
        ShareBackup::generate_shares(secret, 2, 3, TEST_FINGERPRINT, &mut rng);
    let zero = full_secret_backup(secret, &mut rng);
    let mut backups = shares.clone();
    backups.push(zero.clone());

    let found = recovery::find_valid_subset(&images(&backups), TEST_FINGERPRINT, None).unwrap();
    assert_eq!(found.shared_key, shared_key);
    assert!(found.includes_full_secret_backup);
    assert_eq!(found.compatible.len(), 3);

    let recovered = recovery::recover_secret_fuzzy(&backups, TEST_FINGERPRINT, None).unwrap();
    assert_eq!(recovered.secret, secret);
    assert_eq!(recovered.shared_key, shared_key);
    assert_eq!(recovered.full_secret_backup, Some(zero));
    assert_eq!(recovered.compatible_shares, shares);
}

#[test]
fn one_share_of_two_of_three_and_zero_of_the_same_secret() {
    let mut rng = StdRng::seed_from_u64(0);
    let secret = s!(42);
    let (shares, shared_key) =
        ShareBackup::generate_shares(secret, 2, 3, TEST_FINGERPRINT, &mut rng);
    let zero = full_secret_backup(secret, &mut rng);
    let backups = [shares[0].clone(), zero.clone()];

    let recovered = recovery::recover_secret_fuzzy(&backups, TEST_FINGERPRINT, None).unwrap();
    assert_eq!(recovered.secret, secret);
    assert_eq!(recovered.shared_key, shared_key);
    assert_eq!(recovered.full_secret_backup, Some(zero));
    assert_eq!(recovered.compatible_shares, vec![shares[0].clone()]);
}

#[test]
fn two_of_three_and_zero_of_another_secret() {
    let mut rng = StdRng::seed_from_u64(0);
    let secret = s!(42);
    let (shares, shared_key) =
        ShareBackup::generate_shares(secret, 2, 3, TEST_FINGERPRINT, &mut rng);
    let mut backups = shares.clone();
    backups.push(full_secret_backup(s!(7), &mut rng));

    let found = recovery::find_valid_subset(&images(&backups), TEST_FINGERPRINT, None).unwrap();
    assert_eq!(found.shared_key, shared_key);
    assert!(!found.includes_full_secret_backup);
    assert_eq!(found.compatible.len(), 3);

    let recovered = recovery::recover_secret_fuzzy(&backups, TEST_FINGERPRINT, None).unwrap();
    assert_eq!(recovered.secret, secret);
    assert_eq!(recovered.full_secret_backup, None);
    assert_eq!(recovered.compatible_shares, shares);
}

// Weak, so a line through cards of two wallets can pass it by chance
const WEAK_FINGERPRINT: schnorr_fun::frost::Fingerprint = schnorr_fun::frost::Fingerprint {
    bits_per_coeff: 7,
    max_bits_total: 14,
    tag: "test",
};

fn other_wallet(seed: u64) -> Vec<ShareBackup> {
    let mut rng = StdRng::seed_from_u64(seed);
    ShareBackup::generate_shares(s!(7), 2, 3, WEAK_FINGERPRINT, &mut rng).0
}

#[test]
fn a_fingerprint_fluke_gives_way_to_the_full_secret_backup() {
    let secret = s!(42);
    let mut rng = StdRng::seed_from_u64(0);
    let zero = ShareBackup::generate_shares(secret, 1, 1, WEAK_FINGERPRINT, &mut rng).0[0].clone();
    // Seed 73 makes the line through `zero` and this share pass the fingerprint
    let backups = [zero.clone(), other_wallet(73)[0].clone()];

    let fluke = recovery::find_valid_subset(&images(&backups), WEAK_FINGERPRINT, None).unwrap();
    assert_eq!(fluke.shared_key.point_polynomial().len(), 2);

    let recovered = recovery::recover_secret_fuzzy(&backups, WEAK_FINGERPRINT, None).unwrap();
    assert_eq!(recovered.secret, secret);
    assert_eq!(recovered.full_secret_backup, Some(zero));
    assert!(recovered.compatible_shares.is_empty());
}

#[test]
fn a_fingerprint_fluke_gives_way_to_the_real_key() {
    let mut rng = StdRng::seed_from_u64(0);
    let (shares, shared_key) =
        ShareBackup::generate_shares(s!(42), 2, 3, WEAK_FINGERPRINT, &mut rng);
    // Seed 60 makes the line through `#1` and the other wallet's `#2` pass the fingerprint
    let backups = [
        shares[0].clone(),
        other_wallet(60)[1].clone(),
        shares[2].clone(),
    ];

    let fluke = recovery::find_valid_subset(&images(&backups), WEAK_FINGERPRINT, None).unwrap();
    assert_ne!(fluke.shared_key.public_key(), shared_key.public_key());

    let recovered = recovery::recover_secret_fuzzy(&backups, WEAK_FINGERPRINT, None).unwrap();
    assert_eq!(recovered.secret, s!(42));
    assert_eq!(
        recovered.compatible_shares,
        vec![shares[0].clone(), shares[2].clone()]
    );
}

#[test]
fn a_card_failing_its_checksum_on_the_real_key_fails_recovery() {
    let mut rng = StdRng::seed_from_u64(0);
    let (shares, shared_key) =
        ShareBackup::generate_shares(s!(42), 2, 3, WEAK_FINGERPRINT, &mut rng);
    let (_, other_key) = ShareBackup::generate_shares(s!(7), 2, 3, WEAK_FINGERPRINT, &mut rng);
    let share = shares[2].clone().extract_secret(&shared_key).unwrap();
    let bad_checksum = ShareBackup::from_secret_share_and_shared_key(share, &other_key);
    assert_eq!(bad_checksum.share_image(), shares[2].share_image());

    let good = [shares[0].clone(), shares[1].clone()];
    assert!(recovery::recover_secret_fuzzy(&good, WEAK_FINGERPRINT, None).is_some());
    let with_bad = [shares[0].clone(), shares[1].clone(), bad_checksum];
    assert!(recovery::recover_secret_fuzzy(&with_bad, WEAK_FINGERPRINT, None).is_none());
}

/// `count` images of keys nobody holds, at indices from `first_index`.
fn junk_images(count: u32, first_index: u32, rng: &mut StdRng) -> Vec<ShareImage> {
    (0..count)
        .map(|i| ShareImage {
            index: Scalar::<Public, Zero>::from(first_index + i),
            image: g!({ Scalar::<Secret, NonZero>::random(rng) } * G)
                .normalize()
                .mark_zero(),
        })
        .collect()
}

#[test]
fn a_bounded_search_finds_a_large_honest_set_at_once() {
    let mut rng = StdRng::seed_from_u64(7);
    let (shares, shared_key) =
        ShareBackup::generate_shares(s!(42), 12, 12, TEST_FINGERPRINT, &mut rng);
    let images: Vec<ShareImage> = shares.iter().map(|s| s.share_image()).collect();
    // An unbounded search without a threshold tries thousands of subsets before size 12.
    let found = recovery::find_valid_subset_within(&images, TEST_FINGERPRINT, None, 1)
        .unwrap()
        .unwrap();
    assert_eq!(found.shared_key.public_key(), shared_key.public_key());
    assert_eq!(found.compatible.len(), 12);

    // A 2-of-12 key holds fewer fingerprint bits than the whole fingerprint, and still comes
    // out in one step.
    let (shares, shared_key) =
        ShareBackup::generate_shares(s!(43), 2, 12, TEST_FINGERPRINT, &mut rng);
    let images: Vec<ShareImage> = shares.iter().map(|s| s.share_image()).collect();
    let found = recovery::find_valid_subset_within(&images, TEST_FINGERPRINT, None, 1)
        .unwrap()
        .unwrap();
    assert_eq!(found.shared_key.public_key(), shared_key.public_key());
}

#[test]
fn a_bounded_search_gives_up_past_its_work() {
    let mut rng = StdRng::seed_from_u64(8);
    let (shares, shared_key) =
        ShareBackup::generate_shares(s!(42), 3, 3, TEST_FINGERPRINT, &mut rng);
    // Seven junk images at each honest index, ahead of the honest ones.
    let mut images: Vec<ShareImage> = (1..=3)
        .flat_map(|index| (0..7).map(move |_| index))
        .flat_map(|index| junk_images(1, index, &mut rng))
        .collect();
    images.extend(shares.iter().map(|s| s.share_image()));

    assert_eq!(
        recovery::find_valid_subset_within(&images, TEST_FINGERPRINT, Some(3), 100).unwrap_err(),
        recovery::SearchTooLarge
    );
    let found = recovery::find_valid_subset_within(&images, TEST_FINGERPRINT, Some(3), 100_000)
        .unwrap()
        .unwrap();
    assert_eq!(found.shared_key.public_key(), shared_key.public_key());
}

/// A 2-of-n key carries one coefficient's fingerprint bits, so a search without a threshold
/// can't stop early for it. Running out of work must still give the key the search found.
#[test]
fn a_bounded_search_keeps_a_two_of_n_key_it_found() {
    let mut rng = StdRng::seed_from_u64(9);
    let (shares, shared_key) =
        ShareBackup::generate_shares(s!(44), 2, 3, TEST_FINGERPRINT, &mut rng);
    let mut images: Vec<ShareImage> = shares[..2].iter().map(|s| s.share_image()).collect();
    images.extend(junk_images(9, 10, &mut rng));
    let found = recovery::find_valid_subset_within(&images, TEST_FINGERPRINT, None, 60_000)
        .unwrap()
        .expect("the honest pair gives the key");
    assert_eq!(found.shared_key.public_key(), shared_key.public_key());
}
