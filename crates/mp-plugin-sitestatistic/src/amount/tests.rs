//! 期望值由 Python 3.14 与原插件的函数算出。

use super::*;

#[test]
fn sizes_read_like_the_original() {
    let shown = |bytes: f64| size(Some(bytes));
    assert_eq!(size(None), "");
    for (bytes, text) in [
        (0.0, "0.0B"),
        (-0.0, "0.0B"),
        (0.9, "0.0B"),
        (1023.0, "1023.0B"),
        (1024.0, "1.0K"),
        (1_048_575.0, "1024.0K"),
        (1_048_576.0, "1.0M"),
        (GB - 1.0, "1024.0M"),
        (GB, "1.0G"),
        (1.5 * GB, "1.5G"),
        (TB, "1.0T"),
        (PB - 1.0, "1024.0T"),
        (PB, "1.00PB"),
        (1.125 * PB, "1.12PB"),
        (1.375 * PB, "1.38PB"),
        (20.0 * PB, "20.00PB"),
        (-5.0, "-5B"),
        (-2048.7, "-2048B"),
    ] {
        assert_eq!(shown(bytes), text, "{bytes}");
    }
}

#[test]
fn approximate_values_are_marked() {
    assert_eq!(traffic(Some(TB), true, true), "≈ 1.0T");
    assert_eq!(traffic(Some(0.0), false, true), "0.0B");
    assert_eq!(traffic(Some(0.0), true, false), "≈ 0.0B");
    assert_eq!(traffic(Some(0.0), true, true), "≈ 读数未变（实际增量未知）");
}

#[test]
fn counts_and_totals_read_like_the_original() {
    assert_eq!(count(None), "0");
    assert_eq!(count(Some(12.0)), "12.0");
    assert_eq!(count(Some(1_234_567.0)), "1,234,567.0");
    assert_eq!(bonus(None), "0.0");
    assert_eq!(bonus(Some(999.95)), "1,000.0");
    assert_eq!(bonus(Some(1_234_567.25)), "1,234,567.2");
    assert_eq!(bonus(Some(-1234.5)), "-1,234.5");
    assert_eq!(chart_total(&[]), "0");
    assert_eq!(chart_total(&[0.1, 0.2]), "0.3");
    assert_eq!(sum([1e16, 1.0, 1.0]), Some(1e16 + 2.0));
}
