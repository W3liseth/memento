//! Touches connues sur macOS et Linux : leur code Windows, celui de la configuration, et leurs
//! équivalents.

use eframe::egui;

use super::Hotkey;

pub(super) struct Key {
    /// Code de touche virtuelle de Windows.
    vk: u32,
    name: &'static str,
    egui: egui::Key,
    /// Symbole X11 sur Linux, position sur un clavier américain sur macOS.
    #[cfg(target_os = "linux")]
    pub symbol: u32,
    #[cfg(target_os = "macos")]
    pub code: Option<u16>,
}

macro_rules! keys {
    ($($vk:literal $name:literal $key:ident $symbol:literal $code:expr;)*) => {
        &[$(Key {
            vk: $vk,
            name: $name,
            egui: egui::Key::$key,
            #[cfg(target_os = "linux")]
            symbol: $symbol,
            #[cfg(target_os = "macos")]
            code: $code,
        }),*]
    };
}

#[rustfmt::skip]
const KEYS: &[Key] = keys! {
    0x08 "Retour arrière" Backspace 0xFF08 Some(51);
    0x09 "Tabulation" Tab 0xFF09 Some(48);
    0x0D "Entrée" Enter 0xFF0D Some(36);
    0x13 "Pause" Pause 0xFF13 None;
    0x1B "Échap" Escape 0xFF1B Some(53);
    0x20 "Espace" Space 0x0020 Some(49);
    0x21 "Page précédente" PageUp 0xFF55 Some(116);
    0x22 "Page suivante" PageDown 0xFF56 Some(121);
    0x23 "Fin" End 0xFF57 Some(119);
    0x24 "Début" Home 0xFF50 Some(115);
    0x25 "Gauche" ArrowLeft 0xFF51 Some(123);
    0x26 "Haut" ArrowUp 0xFF52 Some(126);
    0x27 "Droite" ArrowRight 0xFF53 Some(124);
    0x28 "Bas" ArrowDown 0xFF54 Some(125);
    0x2C "Impr. écran" PrintScreen 0xFF61 None;
    0x2D "Inser" Insert 0xFF63 Some(114);
    0x2E "Suppr" Delete 0xFFFF Some(117);
    0x30 "0" Num0 0x0030 Some(29);
    0x31 "1" Num1 0x0031 Some(18);
    0x32 "2" Num2 0x0032 Some(19);
    0x33 "3" Num3 0x0033 Some(20);
    0x34 "4" Num4 0x0034 Some(21);
    0x35 "5" Num5 0x0035 Some(23);
    0x36 "6" Num6 0x0036 Some(22);
    0x37 "7" Num7 0x0037 Some(26);
    0x38 "8" Num8 0x0038 Some(28);
    0x39 "9" Num9 0x0039 Some(25);
    0x41 "A" A 0x0061 Some(0);
    0x42 "B" B 0x0062 Some(11);
    0x43 "C" C 0x0063 Some(8);
    0x44 "D" D 0x0064 Some(2);
    0x45 "E" E 0x0065 Some(14);
    0x46 "F" F 0x0066 Some(3);
    0x47 "G" G 0x0067 Some(5);
    0x48 "H" H 0x0068 Some(4);
    0x49 "I" I 0x0069 Some(34);
    0x4A "J" J 0x006A Some(38);
    0x4B "K" K 0x006B Some(40);
    0x4C "L" L 0x006C Some(37);
    0x4D "M" M 0x006D Some(46);
    0x4E "N" N 0x006E Some(45);
    0x4F "O" O 0x006F Some(31);
    0x50 "P" P 0x0070 Some(35);
    0x51 "Q" Q 0x0071 Some(12);
    0x52 "R" R 0x0072 Some(15);
    0x53 "S" S 0x0073 Some(1);
    0x54 "T" T 0x0074 Some(17);
    0x55 "U" U 0x0075 Some(32);
    0x56 "V" V 0x0076 Some(9);
    0x57 "W" W 0x0077 Some(13);
    0x58 "X" X 0x0078 Some(7);
    0x59 "Y" Y 0x0079 Some(16);
    0x5A "Z" Z 0x007A Some(6);
    0x70 "F1" F1 0xFFBE Some(122);
    0x71 "F2" F2 0xFFBF Some(120);
    0x72 "F3" F3 0xFFC0 Some(99);
    0x73 "F4" F4 0xFFC1 Some(118);
    0x74 "F5" F5 0xFFC2 Some(96);
    0x75 "F6" F6 0xFFC3 Some(97);
    0x76 "F7" F7 0xFFC4 Some(98);
    0x77 "F8" F8 0xFFC5 Some(100);
    0x78 "F9" F9 0xFFC6 Some(101);
    0x79 "F10" F10 0xFFC7 Some(109);
    0x7A "F11" F11 0xFFC8 Some(103);
    0x7B "F12" F12 0xFFC9 Some(111);
    0x7C "F13" F13 0xFFCA Some(105);
    0x7D "F14" F14 0xFFCB Some(107);
    0x7E "F15" F15 0xFFCC Some(113);
    0x7F "F16" F16 0xFFCD Some(106);
    0x80 "F17" F17 0xFFCE Some(64);
    0x81 "F18" F18 0xFFCF Some(79);
    0x82 "F19" F19 0xFFD0 Some(80);
    0x83 "F20" F20 0xFFD1 Some(90);
    0x84 "F21" F21 0xFFD2 None;
    0x85 "F22" F22 0xFFD3 None;
    0x86 "F23" F23 0xFFD4 None;
    0x87 "F24" F24 0xFFD5 None;
    0x91 "Arrêt défil." ScrollLock 0xFF14 None;
    0xBA ";" Semicolon 0x003B Some(41);
    0xBB "=" Equals 0x003D Some(24);
    0xBC "," Comma 0x002C Some(43);
    0xBD "-" Minus 0x002D Some(27);
    0xBE "." Period 0x002E Some(47);
    0xBF "/" Slash 0x002F Some(44);
    0xC0 "`" Backtick 0x0060 Some(50);
    0xDB "[" OpenBracket 0x005B Some(33);
    0xDC "\\" Backslash 0x005C Some(42);
    0xDD "]" CloseBracket 0x005D Some(30);
    0xDE "'" Quote 0x0027 Some(39);
};

#[cfg(target_os = "macos")]
impl Key {
    /// Lettre ou signe qu'écrit la touche. Un chiffre a sa place, même s'il faut Maj pour
    /// l'écrire.
    pub fn letter(&self) -> Option<char> {
        let letter = self.name.chars().next()?.to_ascii_lowercase();
        (self.name.len() == 1 && !letter.is_ascii_digit()).then_some(letter)
    }
}

#[cfg(target_os = "linux")]
impl Key {
    /// Nom de son symbole dans la norme XKB, que les portails attendent.
    pub fn symbol_name(&self) -> String {
        match self.symbol {
            0x30..=0x39 | 0x61..=0x7A => self.name.to_lowercase(),
            0xFFBE..=0xFFD5 => self.name.to_owned(),
            symbol => SYMBOLS
                .iter()
                .find(|(known, _)| *known == symbol)
                .map_or_else(String::new, |(_, name)| (*name).to_owned()),
        }
    }
}

#[cfg(target_os = "linux")]
const SYMBOLS: [(u32, &str); 29] = [
    (0xFF08, "BackSpace"),
    (0xFF09, "Tab"),
    (0xFF0D, "Return"),
    (0xFF13, "Pause"),
    (0xFF14, "Scroll_Lock"),
    (0xFF1B, "Escape"),
    (0xFF50, "Home"),
    (0xFF51, "Left"),
    (0xFF52, "Up"),
    (0xFF53, "Right"),
    (0xFF54, "Down"),
    (0xFF55, "Page_Up"),
    (0xFF56, "Page_Down"),
    (0xFF57, "End"),
    (0xFF61, "Print"),
    (0xFF63, "Insert"),
    (0xFFFF, "Delete"),
    (0x20, "space"),
    (0x27, "apostrophe"),
    (0x2C, "comma"),
    (0x2D, "minus"),
    (0x2E, "period"),
    (0x2F, "slash"),
    (0x3B, "semicolon"),
    (0x3D, "equal"),
    (0x5B, "bracketleft"),
    (0x5C, "backslash"),
    (0x5D, "bracketright"),
    (0x60, "grave"),
];

pub(super) fn find(vk: u32) -> Option<&'static Key> {
    KEYS.iter().find(|key| key.vk == vk)
}

pub(super) fn key_name(vk: u32) -> Option<String> {
    Some(find(vk)?.name.to_owned())
}

/// Combinaison enfoncée dans la fenêtre de Memento : ailleurs, le système ne la dirait pas.
/// `None` tant que seuls des modificateurs sont tenus.
pub fn pressed_combination(ctx: &egui::Context) -> Option<Hotkey> {
    ctx.input(|input| {
        let key = KEYS.iter().find(|key| input.key_down(key.egui))?;
        Some(Hotkey {
            ctrl: input.modifiers.ctrl,
            alt: input.modifiers.alt,
            shift: input.modifiers.shift,
            vk: key.vk,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_combination_is_read_from_the_window() {
        let ctx = egui::Context::default();
        let press = |key, modifiers: egui::Modifiers| {
            let event = egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            };
            let input = egui::RawInput {
                events: vec![egui::Event::ModifiersChanged(modifiers), event],
                ..Default::default()
            };
            let mut seen = None;
            let mut output = ctx.run_ui(input, |ui| seen = pressed_combination(ui.ctx()));
            output.textures_delta.clear();
            seen
        };
        let modifiers = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(press(egui::Key::F9, modifiers), Some(Hotkey::default()));
        for (index, key) in KEYS.iter().enumerate() {
            assert!(
                KEYS[..index]
                    .iter()
                    .all(|k| k.vk != key.vk && k.egui != key.egui)
            );
            #[cfg(target_os = "linux")]
            assert!(!key.symbol_name().is_empty(), "{}", key.name);
        }
    }
}
