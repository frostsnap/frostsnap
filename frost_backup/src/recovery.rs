use crate::schnorr_fun_shim::{self, SecretShare, ShareImage, ShareIndex};
use crate::ShareBackup;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use schnorr_fun::{
    frost::{self, Fingerprint, SharedKey},
    fun::prelude::*,
};

/// Errors that can occur during secret recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryError {
    /// No shares were provided
    NoSharesProvided,
    /// The polynomial checksum verification failed
    PolynomialChecksumFailed,
    /// Failed to extract secret from a share
    SecretExtractionFailed,
}

impl core::fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            RecoveryError::NoSharesProvided => write!(f, "No shares provided"),
            RecoveryError::PolynomialChecksumFailed => {
                write!(f, "Polynomial checksum verification failed")
            }
            RecoveryError::SecretExtractionFailed => {
                write!(f, "Failed to extract secret from share")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RecoveryError {}

/// The result of recovering a secret from shares.
#[derive(Debug, Clone)]
pub struct RecoveredSecret {
    /// The recovered secret scalar
    pub secret: Scalar<Secret, Zero>,
    /// The `#0` backup used, if any: it holds the full secret.
    pub full_secret_backup: Option<ShareBackup>,
    /// The `#i` (`i > 0`) shares that were compatible with the recovered shared_key
    pub compatible_shares: Vec<ShareBackup>,
    /// The shared key reconstructed from the shares
    pub shared_key: SharedKey<Normal, Zero>,
}

impl RecoveredSecret {
    fn new(
        secret: Scalar<Secret, Zero>,
        shared_key: SharedKey<Normal, Zero>,
        backups: Vec<ShareBackup>,
    ) -> Self {
        let (full_secret_backups, compatible_shares): (Vec<_>, Vec<_>) = backups
            .into_iter()
            .partition(|backup| backup.index().is_zero());
        RecoveredSecret {
            secret,
            full_secret_backup: full_secret_backups.into_iter().next(),
            compatible_shares,
            shared_key,
        }
    }
}

/// Recovers the original secret from a threshold number of shares.
///
/// The shares must have been generated with the same fingerprint. Note that all
/// shares must be compatible with each other for this to succeed (or you put in
/// a NONE fingerprint).
pub fn recover_secret(
    shares: &[ShareBackup],
    fingerprint: Fingerprint,
) -> Result<RecoveredSecret, RecoveryError> {
    if shares.is_empty() {
        return Err(RecoveryError::NoSharesProvided);
    }

    // A threshold-1 key's `#0` cards are identical, and interpolating a point
    // twice would corrupt the polynomial
    let mut unique: Vec<ShareBackup> = Vec::with_capacity(shares.len());
    for share in shares {
        if !unique.contains(share) {
            unique.push(share.clone());
        }
    }
    let shares = &unique[..];

    // Reconstruct the SharedKey from share images
    let share_images: Vec<_> = shares.iter().map(|backup| backup.share_image()).collect();
    let shared_key = schnorr_fun_shim::shared_key_from_share_images(share_images);

    // Verify the fingerprint matches
    if shared_key
        .check_fingerprint::<sha2::Sha256>(fingerprint)
        .is_none()
    {
        return Err(RecoveryError::PolynomialChecksumFailed);
    }

    // Extract and verify the secret shares against the reconstructed key
    let mut secret_shares = Vec::with_capacity(shares.len());
    for share in shares {
        let secret_share = share
            .clone()
            .extract_secret(&shared_key)
            .map_err(|_| RecoveryError::SecretExtractionFailed)?;
        secret_shares.push(secret_share);
    }

    // Reconstruct the secret
    let reconstructed = SecretShare::recover_secret(&secret_shares);

    Ok(RecoveredSecret::new(
        reconstructed,
        shared_key,
        shares.to_vec(),
    ))
}

/// Recovers the secret from a collection of shares by automatically discovering compatible subsets.
///
/// Like [`find_valid_subset`], but a key is returned only if every given share that lies on it
/// passes [`ShareBackup::extract_secret`]; a candidate that any of them fails is skipped and the
/// search moves on. Duplicates and shares from other keys are tolerated. A share that lies
/// on the key but fails its polynomial checksum is not: it blocks recovery of that key.
///
/// # Arguments
/// * `shares` - A slice of ShareBackup instances to search through
/// * `fingerprint` - The fingerprint that was used when generating the shares
///
/// # Returns
/// * `Some(RecoveredSecret)` - The recovered secret, shares used, and shared key
/// * `None` - If no key is found that every share on it fits
///
/// # Example
/// ```no_run
/// # use frost_backup::{ShareBackup, recovery::recover_secret_fuzzy, Fingerprint};
/// # let mixed_shares: Vec<ShareBackup> = vec![];
/// if let Some(recovered) = recover_secret_fuzzy(&mixed_shares, Fingerprint::default(), None) {
///     println!("Recovered secret using {} shares", recovered.compatible_shares.len());
/// }
/// ```
pub fn recover_secret_fuzzy(
    shares: &[ShareBackup],
    fingerprint: Fingerprint,
    known_threshold: Option<usize>,
) -> Option<RecoveredSecret> {
    // Get share images from all shares
    let share_images: Vec<ShareImage> = shares.iter().map(|s| s.share_image()).collect();

    // A card's 8-bit checksum is tried against several candidate keys here, which the
    // README's single-attempt rule forbids only for keys a coordinator proposes
    let fits = |key: &SharedKey<Normal, Zero>| {
        shares.iter().all(|share| {
            schnorr_fun_shim::share_image(key, share.index()) != share.share_image()
                || share.clone().extract_secret(key).is_ok()
        })
    };
    let subset =
        find_valid_subset_with(&share_images, fingerprint, known_threshold, fits, None).ok()??;
    let shared_key = subset.shared_key;
    let full_secret_image = subset
        .includes_full_secret_backup
        .then(|| schnorr_fun_shim::share_image(&shared_key, Scalar::zero()));
    let compatible_images = full_secret_image
        .into_iter()
        .chain(subset.compatible.into_iter().map(ShareImage::from));

    // Find the ShareBackups that correspond to the compatible images
    let mut compatible_shares = Vec::new();
    for image in compatible_images {
        // Find the first share that has this image (guaranteed present — the images came from the shares)
        let share = shares.iter().find(|s| s.share_image() == image)?;
        compatible_shares.push(share.clone());
    }

    // Extract secret shares
    let mut secret_shares = Vec::with_capacity(compatible_shares.len());
    for share in &compatible_shares {
        let secret_share = share
            .clone()
            .extract_secret(&shared_key)
            .expect("the search only accepts keys every card on it extracts against");
        secret_shares.push(secret_share);
    }

    // Reconstruct the secret
    let reconstructed = SecretShare::recover_secret(&secret_shares);

    Some(RecoveredSecret::new(
        reconstructed,
        shared_key,
        compatible_shares,
    ))
}

/// A key found by [`find_valid_subset`] and the inputs that lie on it.
#[derive(Debug, Clone)]
pub struct ValidSubset {
    pub shared_key: SharedKey<Normal, Zero>,
    /// Whether a `#0` (full secret) backup among the inputs lies on `shared_key`
    pub includes_full_secret_backup: bool,
    /// The `#i` (`i > 0`) images among the inputs that lie on `shared_key`
    pub compatible: BTreeSet<frost::ShareImage>,
}

/// Finds a valid subset of ShareImages that can reconstruct a SharedKey matching the given fingerprint.
///
/// This function tries different combinations of shares to find a valid subset, starting with all shares
/// and progressively trying smaller subsets. It handles duplicate shares at the same index by trying all
/// alternatives when that index is included.
///
/// Note this finds shares that are compatible with each other -- it doesn't
/// find shares that on their own were single share wallets.
///
/// A fingerprint match can be a fluke, so a caller holding the secrets should check each share's
/// polynomial checksum against the returned key, as [`recover_secret_fuzzy`] does.
///
/// # Arguments
/// * `images` - A slice of ShareImages to search through
/// * `fingerprint` - The fingerprint that the reconstructed SharedKey must match
///
/// # Returns
/// * `Some(ValidSubset)` - The reconstructed SharedKey and the images that lie on it
/// * `None` - If no valid subset is found
pub fn find_valid_subset(
    images: &[ShareImage],
    fingerprint: Fingerprint,
    known_threshold: Option<usize>,
) -> Option<ValidSubset> {
    // Without a work limit the search never gives up.
    find_valid_subset_with(images, fingerprint, known_threshold, |_| true, None).unwrap_or(None)
}

/// [`find_valid_subset_within`] ran out of work before it found a key that matches the whole
/// fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchTooLarge;

/// Like [`find_valid_subset`], but gives up once the search has done `max_work` work. A
/// candidate subset of `k` shares costs `k²`, about what interpolating it costs. Before it
/// searches, it tries every share at once, which finds the key in one step when every share
/// lies on it.
pub fn find_valid_subset_within(
    images: &[ShareImage],
    fingerprint: Fingerprint,
    known_threshold: Option<usize>,
    max_work: usize,
) -> Result<Option<ValidSubset>, SearchTooLarge> {
    if let Some(found) = whole_set_match(images, fingerprint, known_threshold) {
        return Ok(Some(found));
    }
    find_valid_subset_with(
        images,
        fingerprint,
        known_threshold,
        |_| true,
        Some(max_work),
    )
}

/// The key through every share, when the shares sit at distinct indices and the key carries
/// every fingerprint bit its coefficients can hold. A key of threshold `t` holds
/// `(t - 1) * bits_per_coeff` bits up to `max_bits_total`. When every share lies on one key, no
/// subset gives another key, so the search would find the same one.
fn whole_set_match(
    images: &[ShareImage],
    fingerprint: Fingerprint,
    known_threshold: Option<usize>,
) -> Option<ValidSubset> {
    let distinct: BTreeSet<ShareImage> = images.iter().copied().collect();
    let indices: BTreeSet<ShareIndex> = distinct.iter().map(|image| image.index).collect();
    if distinct.len() < 2 || indices.len() != distinct.len() {
        return None;
    }
    let shared_key = schnorr_fun_shim::shared_key_from_share_images(distinct);
    let threshold = shared_key.point_polynomial().len();
    if threshold < 2 || known_threshold.is_some_and(|known| threshold != known) {
        return None;
    }
    let bits = shared_key.check_fingerprint::<sha2::Sha256>(fingerprint)?;
    (bits >= carried_bits(&shared_key, fingerprint)).then(|| valid_subset(images, shared_key))
}

/// The fingerprint bits a key of this threshold can carry: one coefficient's worth for each
/// coefficient past the first, up to the whole fingerprint.
fn carried_bits(shared_key: &SharedKey<Normal, Zero>, fingerprint: Fingerprint) -> usize {
    let threshold = shared_key.point_polynomial().len();
    (threshold.saturating_sub(1) * fingerprint.bits_per_coeff as usize)
        .min(fingerprint.max_bits_total as usize)
}

fn find_valid_subset_with(
    images: &[ShareImage],
    fingerprint: Fingerprint,
    known_threshold: Option<usize>,
    accept: impl Fn(&SharedKey<Normal, Zero>) -> bool,
    max_work: Option<usize>,
) -> Result<Option<ValidSubset>, SearchTooLarge> {
    // We need at least 2 images for the fingerprint to actually filter anything
    // -- unless we know explicitly that it's the trivial 1-of-n case then we
    // can just go ahead and choose one. A lone `#0` is let through to the
    // fallback below.
    let min_shares_needed = known_threshold.unwrap_or(1);
    if images.len() < min_shares_needed {
        return Ok(None);
    }
    let mut work = 0usize;

    // Group shares by index to handle duplicates
    let mut shares_by_index: BTreeMap<ShareIndex, Vec<ShareImage>> = BTreeMap::new();
    for image in images {
        shares_by_index.entry(image.index).or_default().push(*image);
    }

    // Get unique indices
    let indices: Vec<ShareIndex> = shares_by_index.keys().copied().collect();
    let n_indices = indices.len();
    let sizes: Vec<_> = match known_threshold {
        Some(known_threshold) => vec![known_threshold],
        None => (2..=n_indices).collect(),
    };
    let mut best_match: Option<(SharedKey<Normal, Zero>, usize)> = None;

    // Try subsets from largest to smallest (but at least 2 shares)
    'outer: for subset_size in sizes {
        // Generate all combinations of indices of the given size
        for index_combo in generate_combinations(&indices, subset_size) {
            // For this combination of indices, try all possible share selections
            for share_combo in generate_share_combinations(&index_combo, &shares_by_index) {
                work = work.saturating_add(subset_size * subset_size);
                if max_work.is_some_and(|max_work| work > max_work) {
                    // A key that carries every fingerprint bit its threshold can hold is the
                    // answer an unbounded search gives too, unless a larger key matched more
                    // bits by chance. A 2-of-n key carries one coefficient's bits, short of the
                    // whole fingerprint, so a search over many shares never stops early for it.
                    match &best_match {
                        Some((key, bits))
                            if *bits > 0 && *bits >= carried_bits(key, fingerprint) =>
                        {
                            break 'outer;
                        }
                        _ => return Err(SearchTooLarge),
                    }
                }
                // Try to reconstruct SharedKey from this combination
                let shared_key =
                    schnorr_fun_shim::shared_key_from_share_images(share_combo.clone());

                // If threshold was specified, enforce strict matching. You
                // might think that since we're only generating combinations of
                // the right size that nothing can go wrong -- but it is
                // possible to get a threshold 2 poly from a 3 shares if they
                // lie on the right polynomial.
                if let Some(expected_threshold) = known_threshold {
                    if shared_key.point_polynomial().len() != expected_threshold {
                        continue;
                    }
                }

                // Check how many fingerprint bits matched
                if let Some(bits_matched) =
                    shared_key.check_fingerprint::<sha2::Sha256>(fingerprint)
                {
                    // Only update if this is better than our current best
                    let is_better = match &best_match {
                        None => true,
                        Some((_, prev_bits)) => bits_matched > *prev_bits,
                    };

                    if is_better && accept(&shared_key) {
                        best_match = Some((shared_key, bits_matched));
                        // Early exit if we found a complete match
                        if bits_matched >= fingerprint.max_bits_total as usize {
                            break 'outer;
                        }
                    }
                }
            }
        }
    }

    let shared_key = match best_match {
        Some((key, _)) => key,
        // No fingerprint can vouch for a lone point, but a `#0` is a key by
        // itself: the 1-of-1 key `[s·G]`
        None if known_threshold.is_none() => {
            let Some(full_secret) = images.iter().find(|image| image.index.is_zero()) else {
                return Ok(None);
            };
            let key = schnorr_fun_shim::shared_key_from_share_images([*full_secret]);
            if !accept(&key) {
                return Ok(None);
            }
            key
        }
        None => return Ok(None),
    };
    Ok(Some(valid_subset(images, shared_key)))
}

/// The inputs that lie on `shared_key`.
fn valid_subset(images: &[ShareImage], shared_key: SharedKey<Normal, Zero>) -> ValidSubset {
    let compatible: Vec<ShareImage> = images
        .iter()
        .cloned()
        .filter(|image| schnorr_fun_shim::share_image(&shared_key, image.index) == *image)
        .collect();

    ValidSubset {
        includes_full_secret_backup: compatible.iter().any(|image| image.index.is_zero()),
        compatible: compatible
            .into_iter()
            .filter_map(ShareImage::non_zero)
            .collect(),
        shared_key,
    }
}

/// Generate all combinations of k elements from a slice
fn generate_combinations<T: Clone>(elements: &[T], k: usize) -> impl Iterator<Item = Vec<T>> + '_ {
    let n = elements.len();

    // Use a vector to track which elements are included in the current combination
    let mut indices = (0..k).collect::<Vec<usize>>();
    let mut first = true;

    core::iter::from_fn(move || {
        if k > n || k == 0 {
            return None;
        }

        if first {
            first = false;
            let combination: Vec<T> = indices.iter().map(|&i| elements[i].clone()).collect();
            return Some(combination);
        }

        // Find the rightmost index that can be incremented
        let mut i = k;
        for j in (0..k).rev() {
            if indices[j] != j + n - k {
                i = j;
                break;
            }
        }

        // If no index can be incremented, we're done
        if i == k {
            return None;
        }

        // Increment the found index and reset all indices to its right
        indices[i] += 1;
        for j in (i + 1)..k {
            indices[j] = indices[j - 1] + 1;
        }

        let combination: Vec<T> = indices.iter().map(|&i| elements[i].clone()).collect();
        Some(combination)
    })
}

/// Generate all possible share combinations for a given set of indices,
/// handling multiple shares at the same index
fn generate_share_combinations<'a>(
    indices: &'a [ShareIndex],
    shares_by_index: &'a BTreeMap<ShareIndex, Vec<ShareImage>>,
) -> impl Iterator<Item = Vec<ShareImage>> + 'a {
    // Get the shares at each index (we know all indices exist in the map)
    let shares_per_index: Vec<&Vec<ShareImage>> = indices
        .iter()
        .map(|index| {
            shares_by_index
                .get(index)
                .expect("index should exist in map")
        })
        .collect();

    let n = indices.len();

    // Initialize indices for each position (all start at 0)
    let mut current_indices = vec![0; n];
    let mut first = true;

    core::iter::from_fn(move || {
        if n == 0 {
            return None;
        }

        if first {
            first = false;
            // Build first combination
            let combination: Vec<ShareImage> = current_indices
                .iter()
                .enumerate()
                .map(|(i, &idx)| shares_per_index[i][idx])
                .collect();
            return Some(combination);
        }

        // Increment indices (like counting in mixed base)
        let mut position = n - 1;
        loop {
            current_indices[position] += 1;

            if current_indices[position] < shares_per_index[position].len() {
                // Successfully incremented, build next combination
                let combination: Vec<ShareImage> = current_indices
                    .iter()
                    .enumerate()
                    .map(|(i, &idx)| shares_per_index[i][idx])
                    .collect();
                return Some(combination);
            }

            // Need to carry over
            current_indices[position] = 0;

            if position == 0 {
                // We've generated all combinations
                return None;
            }

            position -= 1;
        }
    })
}
