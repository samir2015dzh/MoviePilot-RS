use mp_site::SiteUserDataRecord;

use super::*;

fn row(domain: &str, name: &str, upload: Option<f64>) -> SiteUserDataRecord {
    SiteUserDataRecord {
        domain: Some(domain.to_owned()),
        name: Some(name.to_owned()),
        upload,
        ..SiteUserDataRecord::default()
    }
}

/// 同名时用自己的；自己没有时，已删除的旧域名可以接着用，别的站点不行。
#[test]
fn readings_of_other_sites_are_not_used() {
    let known = HashSet::from(["a".to_owned(), "b".to_owned()]);
    let site = row("a", "同名", None);
    let upload = |rows: &[SiteUserDataRecord]| find(rows, &site, &known).and_then(|r| r.upload);
    let (own, other) = (row("a", "同名", Some(1.0)), row("b", "同名", Some(2.0)));
    let old = row("old", "同名", Some(3.0));
    assert_eq!(upload(&[own.clone(), other.clone()]), Some(1.0));
    assert_eq!(upload(&[other.clone(), own.clone()]), Some(1.0));
    assert_eq!(upload(std::slice::from_ref(&other)), None);
    assert_eq!(upload(&[old.clone(), other]), Some(3.0));
    assert_eq!(upload(&[own.clone(), old]), Some(1.0));
    // 改名前的读数对不上，与原插件相同。
    assert_eq!(upload(&[row("a", "旧名", Some(1.0))]), None);
    let failed = SiteUserDataRecord {
        err_msg: Some("失败".to_owned()),
        ..row("a", "同名", Some(9.0))
    };
    assert_eq!(upload(&[own, failed]), Some(1.0));
}

/// 无穷与非数当作没有读数。
#[test]
fn unusable_numbers_are_dropped() {
    let tidied = tidy(row("a", "甲", Some(f64::INFINITY)));
    assert_eq!(tidied.upload, None);
    assert_eq!(tidy(row("a", "甲", Some(f64::NAN))).upload, None);
    assert_eq!(tidy(row("a", "甲", Some(1.5))).upload, Some(1.5));
}
