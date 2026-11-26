/// Finds the largest size on a `granularity` grid for which `succeeds` holds, given that `low`
/// is known to succeed and `high` is known to fail. Assumes success is monotone in size.
/// Each size is tried at most once; the attempt count is `ceil(log2((high - low) / granularity))`.
pub(super) fn largest_success<E>(
    mut low: u64,
    mut high: u64,
    granularity: u64,
    mut succeeds: impl FnMut(u64) -> Result<bool, E>,
) -> Result<u64, E> {
    while high - low > granularity {
        let steps = (high - low) / granularity;
        let middle = low + (steps / 2).max(1) * granularity;
        if succeeds(middle)? {
            low = middle;
        } else {
            high = middle;
        }
    }
    Ok(low)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    const GRANULARITY: u64 = 64 * KIB;

    fn search(threshold: u64, low: u64, high: u64) -> (u64, Vec<u64>) {
        let mut tried = Vec::new();
        let found = largest_success::<Infallible>(low, high, GRANULARITY, |size| {
            tried.push(size);
            Ok(size <= threshold)
        })
        .unwrap_or_else(|never| match never {});
        (found, tried)
    }

    #[test]
    fn bisection_finds_the_largest_success_on_the_grid() {
        let threshold = 3000 * MIB + 5 * GRANULARITY;
        let (found, _) = search(threshold + GRANULARITY / 2, 64 * MIB, 4095 * MIB);
        assert_eq!(found, threshold);
    }

    #[test]
    fn bisection_returns_low_when_the_next_step_fails() {
        let (found, tried) = search(64 * MIB, 64 * MIB, 64 * MIB + GRANULARITY);
        assert_eq!(found, 64 * MIB);
        assert!(tried.is_empty(), "adjacent bounds need no attempt");
    }

    #[test]
    fn bisection_attempt_count_stays_near_twenty() {
        let (_, tried) = search(1000 * MIB, 64 * MIB, 4095 * MIB);
        assert!(tried.len() <= 17, "{} attempts", tried.len());
        assert!(tried.iter().all(|s| s % GRANULARITY == 0));
        let mut unique = tried.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), tried.len(), "no size is tried twice");
    }

    #[test]
    fn bisection_propagates_the_first_error() {
        let result = largest_success(64 * MIB, 4096 * MIB, GRANULARITY, |_| Err("removed"));
        assert_eq!(result, Err("removed"));
    }
}
