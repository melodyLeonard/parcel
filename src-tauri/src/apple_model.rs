pub(crate) fn model(identifier: &str) -> Option<&'static str> {
    Some(match identifier {
        "iPhone10,1" | "iPhone10,4" => "iPhone 8",
        "iPhone10,2" | "iPhone10,5" => "iPhone 8 Plus",
        "iPhone10,3" | "iPhone10,6" => "iPhone X",
        "iPhone11,2" => "iPhone XS",
        "iPhone11,4" | "iPhone11,6" => "iPhone XS Max",
        "iPhone11,8" => "iPhone XR",
        "iPhone12,1" => "iPhone 11",
        "iPhone12,3" => "iPhone 11 Pro",
        "iPhone12,5" => "iPhone 11 Pro Max",
        "iPhone12,8" => "iPhone SE (2nd gen)",
        "iPhone13,1" => "iPhone 12 mini",
        "iPhone13,2" => "iPhone 12",
        "iPhone13,3" => "iPhone 12 Pro",
        "iPhone13,4" => "iPhone 12 Pro Max",
        "iPhone14,2" => "iPhone 13 Pro",
        "iPhone14,3" => "iPhone 13 Pro Max",
        "iPhone14,4" => "iPhone 13 mini",
        "iPhone14,5" => "iPhone 13",
        "iPhone14,6" => "iPhone SE (3rd gen)",
        "iPhone14,7" => "iPhone 14",
        "iPhone14,8" => "iPhone 14 Plus",
        "iPhone15,2" => "iPhone 14 Pro",
        "iPhone15,3" => "iPhone 14 Pro Max",
        "iPhone15,4" => "iPhone 15",
        "iPhone15,5" => "iPhone 15 Plus",
        "iPhone16,1" => "iPhone 15 Pro",
        "iPhone16,2" => "iPhone 15 Pro Max",
        "iPhone17,1" => "iPhone 16 Pro",
        "iPhone17,2" => "iPhone 16 Pro Max",
        "iPhone17,3" => "iPhone 16",
        "iPhone17,4" => "iPhone 16 Plus",
        "iPhone17,5" => "iPhone 16e",
        "iPhone18,1" => "iPhone 17 Pro",
        "iPhone18,2" => "iPhone 17 Pro Max",
        "iPhone18,3" => "iPhone 17",
        "iPhone18,4" => "iPhone Air",
        "iPhone18,5" => "iPhone 17e",
        "iPhone19,2" => "iPhone 18 Pro",
        "iPhone19,3" | "iPhone19,7" => "iPhone 18 Pro Max",
        "iPhone19,4" => "iPhone Duo",

        "iPad6,11" | "iPad6,12" => "iPad (5th gen)",
        "iPad7,5" | "iPad7,6" => "iPad (6th gen)",
        "iPad7,11" | "iPad7,12" => "iPad (7th gen)",
        "iPad11,6" | "iPad11,7" => "iPad (8th gen)",
        "iPad12,1" | "iPad12,2" => "iPad (9th gen)",
        "iPad13,18" | "iPad13,19" => "iPad (10th gen)",
        "iPad15,7" | "iPad15,8" => "iPad (A16)",

        "iPad11,1" | "iPad11,2" => "iPad mini (5th gen)",
        "iPad14,1" | "iPad14,2" => "iPad mini (6th gen)",
        "iPad16,1" | "iPad16,2" => "iPad mini (A17 Pro)",
        "iPad19,1" | "iPad19,2" => "iPad mini (A20 Pro)",

        "iPad11,3" | "iPad11,4" => "iPad Air (3rd gen)",
        "iPad13,1" | "iPad13,2" => "iPad Air (4th gen)",
        "iPad13,16" | "iPad13,17" => "iPad Air (5th gen)",
        "iPad14,8" | "iPad14,9" => "iPad Air 11-inch (M2)",
        "iPad14,10" | "iPad14,11" => "iPad Air 13-inch (M2)",
        "iPad15,3" | "iPad15,4" => "iPad Air 11-inch (M3)",
        "iPad15,5" | "iPad15,6" => "iPad Air 13-inch (M3)",
        "iPad16,8" | "iPad16,9" => "iPad Air 11-inch (M4)",
        "iPad16,10" | "iPad16,11" => "iPad Air 13-inch (M4)",

        "iPad6,3" | "iPad6,4" => "iPad Pro 9.7-inch",
        "iPad6,7" | "iPad6,8" => "iPad Pro 12.9-inch (1st gen)",
        "iPad7,1" | "iPad7,2" => "iPad Pro 12.9-inch (2nd gen)",
        "iPad7,3" | "iPad7,4" => "iPad Pro 10.5-inch",
        "iPad8,1" | "iPad8,2" | "iPad8,3" | "iPad8,4" => "iPad Pro 11-inch (1st gen)",
        "iPad8,5" | "iPad8,6" | "iPad8,7" | "iPad8,8" => "iPad Pro 12.9-inch (3rd gen)",
        "iPad8,9" | "iPad8,10" => "iPad Pro 11-inch (2nd gen)",
        "iPad8,11" | "iPad8,12" => "iPad Pro 12.9-inch (4th gen)",
        "iPad13,4" | "iPad13,5" | "iPad13,6" | "iPad13,7" => "iPad Pro 11-inch (3rd gen)",
        "iPad13,8" | "iPad13,9" | "iPad13,10" | "iPad13,11" => "iPad Pro 12.9-inch (5th gen)",
        "iPad14,3" | "iPad14,4" => "iPad Pro 11-inch (4th gen)",
        "iPad14,5" | "iPad14,6" => "iPad Pro 12.9-inch (6th gen)",
        "iPad16,3" | "iPad16,4" => "iPad Pro 11-inch (M4)",
        "iPad16,5" | "iPad16,6" => "iPad Pro 13-inch (M4)",
        "iPad17,1" | "iPad17,2" => "iPad Pro 11-inch (M5)",
        "iPad17,3" | "iPad17,4" => "iPad Pro 13-inch (M5)",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::model;

    #[test]
    fn distinguishes_phone_variants() {
        assert_eq!(model("iPhone13,3"), Some("iPhone 12 Pro"));
        assert_eq!(model("iPhone13,4"), Some("iPhone 12 Pro Max"));
        assert_eq!(model("iPhone18,4"), Some("iPhone Air"));
    }

    #[test]
    fn distinguishes_tablet_sizes_but_groups_cellular_variants() {
        assert_eq!(model("iPad15,7"), Some("iPad (A16)"));
        assert_eq!(model("iPad15,8"), Some("iPad (A16)"));
        assert_eq!(model("iPad17,1"), Some("iPad Pro 11-inch (M5)"));
        assert_eq!(model("iPad17,4"), Some("iPad Pro 13-inch (M5)"));
    }

    #[test]
    fn leaves_unknown_devices_and_simulators_to_the_caller() {
        for id in ["", "arm64", "x86_64", "iPad15,70", "iPhone99,1"] {
            assert_eq!(model(id), None);
        }
    }
}
