//! The extensions offered in `prism://extensions`. Everything else in the
//! Chrome Web Store installs from the store's own page.

use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Item {
    pub id: &'static str,
    pub name: &'static str,
    pub what: &'static str,
    pub category: &'static str,
}

const fn item(id: &'static str, name: &'static str, category: &'static str, what: &'static str) -> Item {
    Item { id, name, what, category }
}

pub const CATALOG: [Item; 16] = [
    item("nngceckbapebfimnlniiiahkandclblb", "Bitwarden", "Passwords", "Open-source password manager that syncs across your devices"),
    item("ghmbeldphafepmbegfdlkpapadhbakde", "Proton Pass", "Passwords", "Password manager with hide-my-email aliases"),
    item("mnjggcdmjocbbbhaepdhchncahnbgone", "SponsorBlock", "Video", "Skips sponsors, intros and reminders in YouTube videos"),
    item("gebbhagfogifgggkldgodflihgfeippi", "Return YouTube Dislike", "Video", "Shows the dislike count again"),
    item("ponfpcnoihfmfllpaingbgckeeldkhle", "Enhancer for YouTube", "Video", "Playback speed, volume and player controls"),
    item("eimadpbcbfnmbkopoojfekhnkhdbieeh", "Dark Reader", "Appearance", "A dark theme for every website"),
    item("clngdbkpkpeebahjckkjfobafhncgmne", "Stylus", "Appearance", "Install and write themes for websites"),
    item("dhdgffkkebhmkfjojejmpbldmpobfkfo", "Tampermonkey", "Tools", "The best-known userscript manager"),
    item("ddkjiahejlhfcafbddmgiahcphecmpfh", "uBlock Origin Lite", "Privacy", "Extra content blocking besides Prism's own"),
    item("pkehgijcmpdhfbdbbnkijodmdjhbjlgp", "Privacy Badger", "Privacy", "Learns to block invisible trackers"),
    item("aapbdbdomjkkjkaonfhkkikfgjllcleb", "Google Translate", "Language", "Translates selected text and whole pages"),
    item("oldceeleldhonbafppcapldpdifcinji", "LanguageTool", "Language", "Checks spelling and grammar while you type"),
    item("cofdbpoegempjloogbagkncekinflcnj", "DeepL", "Language", "Translation and writing help"),
    item("dbepggeogbaibhgnhhndojpepiihcmeb", "Vimium", "Tools", "Browse with the keyboard"),
    item("ldgfbffkinooeloadekpmfoklnobpien", "Raindrop.io", "Tools", "Save and organise links"),
    item("oboonakemofpalcgghocfoadofidjkkk", "KeePassXC-Browser", "Passwords", "Fills in logins from KeePassXC on this computer"),
];

#[cfg(test)]
mod tests {
    #[test]
    fn ids_are_valid_and_unique() {
        let mut ids: Vec<_> = super::CATALOG.iter().map(|i| i.id).collect();
        assert!(ids.iter().all(|id| super::super::crx::valid_id(id)));
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), super::CATALOG.len());
    }
}
