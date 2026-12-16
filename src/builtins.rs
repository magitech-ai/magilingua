//! Source names and capability requirements shared by the checker and interpreter.

use crate::types::Effect;

macro_rules! builtins {
    ($( $variant:ident => ($name:literal, $effect:expr) ),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Builtin { $( $variant ),+ }

        impl Builtin {
            pub(crate) fn lookup(name: &str) -> Option<Self> {
                match name {
                    $( $name => Some(Self::$variant), )+
                    _ => None,
                }
            }

            pub(crate) fn name(self) -> &'static str {
                match self { $( Self::$variant => $name, )+ }
            }

            pub(crate) fn effect(self) -> Option<Effect> {
                match self { $( Self::$variant => $effect, )+ }
            }
        }
    };
}

builtins! {
    Print => ("print", Some(Effect::Io)),
    Str => ("str", None),
    TypeOf => ("type_of", None),
    Len => ("len", None),
    Push => ("push", None),
    Pop => ("pop", None),
    Get => ("get", None),
    Set => ("set", None),
    Keys => ("keys", None),
    Has => ("has", None),
    Join => ("join", None),
    Split => ("split", None),
    Trim => ("trim", None),
    Contains => ("contains", None),
    StartsWith => ("starts_with", None),
    EndsWith => ("ends_with", None),
    Chars => ("chars", None),
    ParseInt => ("parse_int", None),
    ParseFloat => ("parse_float", None),
    Abs => ("abs", None),
    Min => ("min", None),
    Max => ("max", None),
    Range => ("range", None),
    Sort => ("sort", None),
    SortBy => ("sort_by", None),
    ParseJson => ("parse_json", None),
    ToJson => ("to_json", None),
    JsonType => ("json_type", None),
    JsonGet => ("json_get", None),
    JsonIndex => ("json_index", None),
    JsonStr => ("json_str", None),
    JsonInt => ("json_int", None),
    JsonFloat => ("json_float", None),
    JsonBool => ("json_bool", None),
    JsonLen => ("json_len", None),
    JsonKeys => ("json_keys", None),
    JsonNull => ("json_null", None),
    JsonFromBool => ("json_from_bool", None),
    JsonFromInt => ("json_from_int", None),
    JsonFromFloat => ("json_from_float", None),
    JsonFromStr => ("json_from_str", None),
    JsonArray => ("json_array", None),
    JsonObject => ("json_object", None),
    Assert => ("assert", None),
    AssertEq => ("assert_eq", None),
    Panic => ("panic", None),
    Float => ("float", None),
    Int => ("int", None),
    ClockMs => ("clock_ms", Some(Effect::Time)),
    RandInt => ("rand_int", Some(Effect::Rand)),
    ReadFile => ("read_file", Some(Effect::Fs)),
    WriteFile => ("write_file", Some(Effect::Fs)),
}
