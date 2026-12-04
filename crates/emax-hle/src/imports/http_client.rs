//! Rows for `libHttpClient.GDK.dll` — the census family `http_client`. Every row binds to the offline HLE in
//! `crate::http_client`, so the title's Xbox services bring-up never traps; `family_ownership` in `mod.rs` checks that
//! every row names the one DLL and that `platform` no longer claims it.

use super::{ImportRule, Key, Rule, RuleTable};
use crate::http_client::{
    HCCleanupAsync, HCInitialize, HCSettingsGetTraceLevel, HCTraceImplMessage,
    HCTraceSetEtwEnabled, call, response,
};

pub(super) static ROWS: RuleTable = RuleTable(&[
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCCleanupAsync"),
        rule: Rule::Hle(HCCleanupAsync as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCInitialize"),
        rule: Rule::Hle(HCInitialize as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallCloseHandle"),
        rule: Rule::Hle(call::HCHttpCallCloseHandle as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallCreate"),
        rule: Rule::Hle(call::HCHttpCallCreate as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallDuplicateHandle"),
        rule: Rule::Hle(call::HCHttpCallDuplicateHandle as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallGetRequestUrl"),
        rule: Rule::Hle(call::HCHttpCallGetRequestUrl as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallPerformAsync"),
        rule: Rule::Hle(call::HCHttpCallPerformAsync as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetHeaderAtIndex"),
        rule: Rule::Hle(call::HCHttpCallRequestGetHeaderAtIndex as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetNumHeaders"),
        rule: Rule::Hle(call::HCHttpCallRequestGetNumHeaders as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetRequestBodyBytes"),
        rule: Rule::Hle(call::HCHttpCallRequestGetRequestBodyBytes as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetRetryAllowed"),
        rule: Rule::Hle(call::HCHttpCallRequestGetRetryAllowed as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetRetryCacheId"),
        rule: Rule::Hle(call::HCHttpCallRequestGetRetryCacheId as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetRetryDelay"),
        rule: Rule::Hle(call::HCHttpCallRequestGetRetryDelay as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetTimeout"),
        rule: Rule::Hle(call::HCHttpCallRequestGetTimeout as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetTimeoutWindow"),
        rule: Rule::Hle(call::HCHttpCallRequestGetTimeoutWindow as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestGetUrl"),
        rule: Rule::Hle(call::HCHttpCallRequestGetUrl as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetHeader"),
        rule: Rule::Hle(call::HCHttpCallRequestSetHeader as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetRequestBodyBytes"),
        rule: Rule::Hle(call::HCHttpCallRequestSetRequestBodyBytes as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetRequestBodyString"),
        rule: Rule::Hle(call::HCHttpCallRequestSetRequestBodyString as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetRetryAllowed"),
        rule: Rule::Hle(call::HCHttpCallRequestSetRetryAllowed as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetRetryCacheId"),
        rule: Rule::Hle(call::HCHttpCallRequestSetRetryCacheId as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetRetryDelay"),
        rule: Rule::Hle(call::HCHttpCallRequestSetRetryDelay as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetTimeout"),
        rule: Rule::Hle(call::HCHttpCallRequestSetTimeout as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetTimeoutWindow"),
        rule: Rule::Hle(call::HCHttpCallRequestSetTimeoutWindow as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallRequestSetUrl"),
        rule: Rule::Hle(call::HCHttpCallRequestSetUrl as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetHeader"),
        rule: Rule::Hle(response::HCHttpCallResponseGetHeader as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetHeaderAtIndex"),
        rule: Rule::Hle(response::HCHttpCallResponseGetHeaderAtIndex as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetNetworkErrorCode"),
        rule: Rule::Hle(response::HCHttpCallResponseGetNetworkErrorCode as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetNumHeaders"),
        rule: Rule::Hle(response::HCHttpCallResponseGetNumHeaders as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetPlatformNetworkErrorMessage"),
        rule: Rule::Hle(response::HCHttpCallResponseGetPlatformNetworkErrorMessage as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetResponseBodyBytes"),
        rule: Rule::Hle(response::HCHttpCallResponseGetResponseBodyBytes as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetResponseBodyBytesSize"),
        rule: Rule::Hle(response::HCHttpCallResponseGetResponseBodyBytesSize as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetResponseString"),
        rule: Rule::Hle(response::HCHttpCallResponseGetResponseString as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallResponseGetStatusCode"),
        rule: Rule::Hle(response::HCHttpCallResponseGetStatusCode as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCHttpCallSetTracing"),
        rule: Rule::Hle(call::HCHttpCallSetTracing as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCSettingsGetTraceLevel"),
        rule: Rule::Hle(HCSettingsGetTraceLevel as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCTraceImplMessage"),
        rule: Rule::Hle(HCTraceImplMessage as *const ()),
    },
    ImportRule {
        dll: "libhttpclient.gdk",
        key: Key::Name("HCTraceSetEtwEnabled"),
        rule: Rule::Hle(HCTraceSetEtwEnabled as *const ()),
    },
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::http_client::{
        HCCleanupAsync, HCInitialize, HCSettingsGetTraceLevel, HCTraceImplMessage,
        HCTraceSetEtwEnabled, call, response,
    };
    use crate::imports::{ImportKey, Rule, RuleKind, lookup};

    /// The 38 libHttpClient imports the census found: the DLL stem the binder uses, the imported name and the HLE
    /// entry that answers it.
    const HTTP_CLIENT_IMPORTS: [(&str, &str, *const ()); 38] = [
        (
            "libhttpclient.gdk",
            "HCCleanupAsync",
            HCCleanupAsync as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCInitialize",
            HCInitialize as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallCloseHandle",
            call::HCHttpCallCloseHandle as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallCreate",
            call::HCHttpCallCreate as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallDuplicateHandle",
            call::HCHttpCallDuplicateHandle as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallGetRequestUrl",
            call::HCHttpCallGetRequestUrl as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallPerformAsync",
            call::HCHttpCallPerformAsync as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetHeaderAtIndex",
            call::HCHttpCallRequestGetHeaderAtIndex as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetNumHeaders",
            call::HCHttpCallRequestGetNumHeaders as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetRequestBodyBytes",
            call::HCHttpCallRequestGetRequestBodyBytes as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetRetryAllowed",
            call::HCHttpCallRequestGetRetryAllowed as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetRetryCacheId",
            call::HCHttpCallRequestGetRetryCacheId as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetRetryDelay",
            call::HCHttpCallRequestGetRetryDelay as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetTimeout",
            call::HCHttpCallRequestGetTimeout as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetTimeoutWindow",
            call::HCHttpCallRequestGetTimeoutWindow as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestGetUrl",
            call::HCHttpCallRequestGetUrl as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetHeader",
            call::HCHttpCallRequestSetHeader as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetRequestBodyBytes",
            call::HCHttpCallRequestSetRequestBodyBytes as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetRequestBodyString",
            call::HCHttpCallRequestSetRequestBodyString as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetRetryAllowed",
            call::HCHttpCallRequestSetRetryAllowed as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetRetryCacheId",
            call::HCHttpCallRequestSetRetryCacheId as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetRetryDelay",
            call::HCHttpCallRequestSetRetryDelay as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetTimeout",
            call::HCHttpCallRequestSetTimeout as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetTimeoutWindow",
            call::HCHttpCallRequestSetTimeoutWindow as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallRequestSetUrl",
            call::HCHttpCallRequestSetUrl as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetHeader",
            response::HCHttpCallResponseGetHeader as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetHeaderAtIndex",
            response::HCHttpCallResponseGetHeaderAtIndex as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetNetworkErrorCode",
            response::HCHttpCallResponseGetNetworkErrorCode as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetNumHeaders",
            response::HCHttpCallResponseGetNumHeaders as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetPlatformNetworkErrorMessage",
            response::HCHttpCallResponseGetPlatformNetworkErrorMessage as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetResponseBodyBytes",
            response::HCHttpCallResponseGetResponseBodyBytes as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetResponseBodyBytesSize",
            response::HCHttpCallResponseGetResponseBodyBytesSize as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetResponseString",
            response::HCHttpCallResponseGetResponseString as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallResponseGetStatusCode",
            response::HCHttpCallResponseGetStatusCode as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCHttpCallSetTracing",
            call::HCHttpCallSetTracing as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCSettingsGetTraceLevel",
            HCSettingsGetTraceLevel as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCTraceImplMessage",
            HCTraceImplMessage as *const (),
        ),
        (
            "libhttpclient.gdk",
            "HCTraceSetEtwEnabled",
            HCTraceSetEtwEnabled as *const (),
        ),
    ];

    #[test]
    fn http_client_rows_are_hle() {
        assert_eq!(ROWS.0.len(), HTTP_CLIENT_IMPORTS.len(), "the roster");
        for (stem, name, address) in HTTP_CLIENT_IMPORTS {
            for dll in [stem, "libHttpClient.GDK.dll", "LIBHTTPCLIENT.GDK.DLL"] {
                let source = lookup(dll, ImportKey::Name(name))
                    .unwrap_or_else(|| panic!("{dll}!{name} must resolve"));
                assert_eq!(source.kind, RuleKind::Hle, "{dll}!{name}");
                assert_eq!(source.rule, Rule::Hle(address), "{dll}!{name}");
            }
        }
    }

    #[test]
    fn http_client_unlisted_still_trap() {
        for key in [
            ImportKey::Name("HCHttpCallRequestSetSSLValidation"),
            ImportKey::Ordinal(1),
            ImportKey::Name("VirtualAlloc"),
        ] {
            assert_eq!(
                lookup("libhttpclient.gdk", key),
                None,
                "libhttpclient.gdk!{key:?} must keep the unknown-import trap"
            );
        }
    }
}
