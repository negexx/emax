//! Rows for the MSVC C++ runtime DLLs (`vcruntime*`, `msvcp*`, `concrt*`) and direct `ucrtbase` imports, the census
//! family `msvc_runtime`. Every reviewed import forwards to the same-named export of its own DLL in System32 as a
//! required binding: the title's C++ startup, stream and exception machinery calls them as real functions, and the data
//! exports (`??_7…` vtables, `?id@…` locale ids) hand the caller an address it reads. The two deliberate stops
//! (`__std_terminate` and `_purecall`) keep the unknown-import trap; `_set_purecall_handler` is the family's one
//! counted stub. `_CxxThrowException`, its one earlier HLE row, raises the exception with the title's image base, and
//! both `?_Fiopen@std@@` overloads are HLE rows that open through the loader's file hooks. `family_ownership` in
//! `mod.rs` checks that every row here names one of those DLLs.

use super::{ImportRule, Key, Rule, RuleTable};

pub(super) static ROWS: RuleTable = RuleTable(&[
    // System32 only: every row loads the PC's installed v14 redistributable by file name, so the search never falls
    // back to the title folder. The required form keeps every row away from the optional `E_FAIL` stub: a missing
    // export traps instead of handing the title a stub. For a data export that trap is still a code address the title
    // reads and never calls, so the trap never fires; every listed data export has shipped in msvcp140 since 14.0, and
    // the export-existence test checks each one on the test machine. A data-export rule that fails the bind instead is
    // a recorded follow-up.
    //
    // The v14 ABI: startup, exception dispatch, RTTI and the C memory intrinsics the compiler emits.
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__C_specific_handler"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__C_specific_handler",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__CxxFrameHandler3"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__CxxFrameHandler3",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__RTDynamicCast"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__RTDynamicCast",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__current_exception"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__current_exception",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__current_exception_context"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__current_exception_context",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__intrinsic_setjmp"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__intrinsic_setjmp",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__std_exception_copy"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__std_exception_copy",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__std_exception_destroy"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__std_exception_destroy",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("__std_type_info_compare"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "__std_type_info_compare",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("longjmp"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "longjmp",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("memchr"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "memchr",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("memcmp"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "memcmp",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("memcpy"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "memcpy",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("memmove"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "memmove",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("memset"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "memset",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("strchr"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "strchr",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("strrchr"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "strrchr",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("strstr"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "strstr",
        },
    },
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("wcsrchr"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140.dll",
            symbol: "wcsrchr",
        },
    },
    // Frame handler 4 ships in its own DLL on the v14 ABI.
    ImportRule {
        dll: "vcruntime140_1",
        key: Key::Name("__CxxFrameHandler4"),
        rule: Rule::RequiredSystemDll {
            dll: "vcruntime140_1.dll",
            symbol: "__CxxFrameHandler4",
        },
    },
    // The v14 C++ standard library: stream, locale, iostream and concurrency machinery. The data exports among
    // them (`??_7...` vtables, `?id@...` locale ids, `?_Id_cnt...`) need the required form: the title reads the
    // address, and an `E_FAIL` stub would hand it a code address as data. The required form still traps a missing
    // export as a trap thunk, which the title reads and never calls; every listed data export has shipped in msvcp140
    // since 14.0, and the export-existence test checks each one on the test machine. A data-export rule that fails the
    // bind instead is a recorded follow-up.
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "??0?$basic_iostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0?$basic_iostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "??0?$basic_iostream@_WU?$char_traits@_W@std@@@std@@QEAA@PEAV?$basic_streambuf@_WU?$char_traits@_W@std@@@1@@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0?$basic_iostream@_WU?$char_traits@_W@std@@@std@@QEAA@PEAV?$basic_streambuf@_WU?$char_traits@_W@std@@@1@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??0?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@IEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@IEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??0_Locinfo@std@@QEAA@HPEBD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0_Locinfo@std@@QEAA@HPEBD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??0_Lockit@std@@QEAA@H@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0_Lockit@std@@QEAA@H@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??0ios_base@std@@IEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??0ios_base@std@@IEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1?$basic_ios@_WU?$char_traits@_W@std@@@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1?$basic_ios@_WU?$char_traits@_W@std@@@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1?$basic_iostream@DU?$char_traits@D@std@@@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1?$basic_iostream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1?$basic_iostream@_WU?$char_traits@_W@std@@@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1?$basic_iostream@_WU?$char_traits@_W@std@@@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1_Locinfo@std@@QEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1_Locinfo@std@@QEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1_Lockit@std@@QEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1_Lockit@std@@QEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??1ios_base@std@@UEAA@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??1ios_base@std@@UEAA@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??4?$_Yarn@D@std@@QEAAAEAV01@PEBD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??4?$_Yarn@D@std@@QEAAAEAV01@PEBD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAH@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAH@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@H@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@H@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@I@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@I@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@J@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@M@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@M@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@PEBX@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@PEBX@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@_K@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@_K@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??Bid@locale@std@@QEAA_KXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??Bid@locale@std@@QEAA_KXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??_7?$basic_ios@DU?$char_traits@D@std@@@std@@6B@"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??_7?$basic_ios@DU?$char_traits@D@std@@@std@@6B@",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??_7?$basic_ios@_WU?$char_traits@_W@std@@@std@@6B@"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??_7?$basic_ios@_WU?$char_traits@_W@std@@@std@@6B@",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("??_7ios_base@std@@6B@"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "??_7ios_base@std@@6B@",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?_Getcat@?$codecvt@DDU_Mbstatet@@@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Getcat@?$codecvt@DDU_Mbstatet@@@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Getcat@?$ctype@_W@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Getcat@?$ctype@_W@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Gninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Gninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Id_cnt@id@locale@std@@0HA"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Id_cnt@id@locale@std@@0HA",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Init@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Init@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Ios_base_dtor@ios_base@std@@CAXPEAV12@@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Ios_base_dtor@ios_base@std@@CAXPEAV12@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Lock@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Lock@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Makeloc@_Locimp@locale@std@@CAPEAV123@AEBV_Locinfo@3@HPEAV123@PEBV23@@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Makeloc@_Locimp@locale@std@@CAPEAV123@AEBV_Locinfo@3@HPEAV123@PEBV23@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_New_Locimp@_Locimp@locale@std@@CAPEAV123@_N@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_New_Locimp@_Locimp@locale@std@@CAPEAV123@_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Osfx@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Osfx@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Osfx@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Osfx@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Pninc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@IEAAPEA_WXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Pninc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@IEAAPEA_WXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Random_device@std@@YAIXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Random_device@std@@YAIXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Syserror_map@std@@YAPEBDH@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Syserror_map@std@@YAPEBDH@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Throw_C_error@std@@YAXH@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Throw_C_error@std@@YAXH@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Unlock@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Unlock@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Winerror_map@std@@YAHH@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Winerror_map@std@@YAHH@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Xbad_alloc@std@@YAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Xbad_alloc@std@@YAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Xbad_function_call@std@@YAXXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Xbad_function_call@std@@YAXXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Xinvalid_argument@std@@YAXPEBD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Xinvalid_argument@std@@YAXPEBD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Xlength_error@std@@YAXPEBD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Xlength_error@std@@YAXPEBD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Xout_of_range@std@@YAXPEBD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Xout_of_range@std@@YAXPEBD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Xruntime_error@std@@YAXPEBD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?_Xruntime_error@std@@YAXPEBD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?always_noconv@codecvt_base@std@@QEBA_NXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?always_noconv@codecvt_base@std@@QEBA_NXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?classic@locale@std@@SAAEBV12@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?classic@locale@std@@SAAEBV12@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?clear@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?clear@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?flush@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?flush@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?flush@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV12@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?flush@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV12@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?getloc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEBA?AVlocale@2@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?getloc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEBA?AVlocale@2@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?getloc@ios_base@std@@QEBA?AVlocale@2@XZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?getloc@ios_base@std@@QEBA?AVlocale@2@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?good@ios_base@std@@QEBA_NXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?good@ios_base@std@@QEBA_NXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?id@?$codecvt@DDU_Mbstatet@@@std@@2V0locale@2@A"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?id@?$codecvt@DDU_Mbstatet@@@std@@2V0locale@2@A",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?id@?$ctype@_W@std@@2V0locale@2@A"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?id@?$ctype@_W@std@@2V0locale@2@A",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?imbue@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAA?AVlocale@2@AEBV32@@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?imbue@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAA?AVlocale@2@AEBV32@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?imbue@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAXAEBVlocale@2@@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?imbue@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAXAEBVlocale@2@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?in@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?in@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?out@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?out@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?read@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEAD_J@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?read@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEAD_J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@V?$fpos@U_Mbstatet@@@2@@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@V?$fpos@U_Mbstatet@@@2@@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@_JH@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@_JH@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?setbuf@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAPEAV12@PEA_W_J@Z",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?setbuf@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAPEAV12@PEA_W_J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?setstate@?$basic_ios@_WU?$char_traits@_W@std@@@std@@QEAAXH_N@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?setstate@?$basic_ios@_WU?$char_traits@_W@std@@@std@@QEAAXH_N@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?showmanyc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?showmanyc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?sputc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?sputc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?sputc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@QEAAG_W@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?sputc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@QEAAG_W@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?sync@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAHXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?sync@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAHXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?tellg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?tellg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name(
            "?tellp@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ",
        ),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?tellp@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?uflow@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAGXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?uflow@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAGXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?uncaught_exception@std@@YA_NXZ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?uncaught_exception@std@@YA_NXZ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?unshift@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEAD1AEAPEAD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?unshift@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEAD1AEAPEAD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?widen@?$ctype@_W@std@@QEBA_WD@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?widen@?$ctype@_W@std@@QEBA_WD@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?write@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEBD_J@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?write@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEBD_J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?xsgetn@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JPEA_W_J@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?xsgetn@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JPEA_W_J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?xsputn@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JPEB_W_J@Z"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "?xsputn@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JPEB_W_J@Z",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("_Mtx_destroy_in_situ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "_Mtx_destroy_in_situ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("_Mtx_init_in_situ"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "_Mtx_init_in_situ",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("_Mtx_lock"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "_Mtx_lock",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("_Mtx_unlock"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "_Mtx_unlock",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("_Query_perf_counter"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "_Query_perf_counter",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("_Query_perf_frequency"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "_Query_perf_frequency",
        },
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("_Xtime_get_ticks"),
        rule: Rule::RequiredSystemDll {
            dll: "msvcp140.dll",
            symbol: "_Xtime_get_ticks",
        },
    },
    // The title's C++ throw (`crt.rs`): a forwarded `_CxxThrowException` would find no image base for the
    // loader-mapped title and raise with 0, so this entry point raises the exception with the title's base.
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("_CxxThrowException"),
        rule: Rule::Hle(crate::crt::cxx_throw_exception as *const ()),
    },
    // Counted stub: the host installs no purecall handler, and the title's registration would replace the host's.
    ImportRule {
        dll: "vcruntime140",
        key: Key::Name("_set_purecall_handler"),
        rule: Rule::Stub { ret: 0 },
    },
    // The two `_Fiopen` overloads (slice F goal 8): the C++ stream open goes through the loader's file hooks exactly
    // like `fopen`, and `fclose` releases the hooked handle behind the stream.
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z"),
        rule: Rule::Hle(crate::crt::fiopen_narrow as *const ()),
    },
    ImportRule {
        dll: "msvcp140",
        key: Key::Name("?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z"),
        rule: Rule::Hle(crate::crt::fiopen_wide as *const ()),
    },
]);

/// The reviewed `msvc_runtime` roster: the import-table DLL (lowercase), the symbol and the System32 target file.
#[cfg(test)]
const MSVC_FORWARDS: [(&str, &str, &str); 131] = [
    ("vcruntime140", "__C_specific_handler", "vcruntime140.dll"),
    ("vcruntime140", "__CxxFrameHandler3", "vcruntime140.dll"),
    ("vcruntime140", "__RTDynamicCast", "vcruntime140.dll"),
    ("vcruntime140", "__current_exception", "vcruntime140.dll"),
    (
        "vcruntime140",
        "__current_exception_context",
        "vcruntime140.dll",
    ),
    ("vcruntime140", "__intrinsic_setjmp", "vcruntime140.dll"),
    ("vcruntime140", "__std_exception_copy", "vcruntime140.dll"),
    (
        "vcruntime140",
        "__std_exception_destroy",
        "vcruntime140.dll",
    ),
    (
        "vcruntime140",
        "__std_type_info_compare",
        "vcruntime140.dll",
    ),
    ("vcruntime140", "longjmp", "vcruntime140.dll"),
    ("vcruntime140", "memchr", "vcruntime140.dll"),
    ("vcruntime140", "memcmp", "vcruntime140.dll"),
    ("vcruntime140", "memcpy", "vcruntime140.dll"),
    ("vcruntime140", "memmove", "vcruntime140.dll"),
    ("vcruntime140", "memset", "vcruntime140.dll"),
    ("vcruntime140", "strchr", "vcruntime140.dll"),
    ("vcruntime140", "strrchr", "vcruntime140.dll"),
    ("vcruntime140", "strstr", "vcruntime140.dll"),
    ("vcruntime140", "wcsrchr", "vcruntime140.dll"),
    ("vcruntime140_1", "__CxxFrameHandler4", "vcruntime140_1.dll"),
    (
        "msvcp140",
        "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??0?$basic_iostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??0?$basic_iostream@_WU?$char_traits@_W@std@@@std@@QEAA@PEAV?$basic_streambuf@_WU?$char_traits@_W@std@@@1@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??0?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@IEAA@XZ",
        "msvcp140.dll",
    ),
    ("msvcp140", "??0_Locinfo@std@@QEAA@HPEBD@Z", "msvcp140.dll"),
    ("msvcp140", "??0_Lockit@std@@QEAA@H@Z", "msvcp140.dll"),
    ("msvcp140", "??0ios_base@std@@IEAA@XZ", "msvcp140.dll"),
    (
        "msvcp140",
        "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??1?$basic_ios@_WU?$char_traits@_W@std@@@std@@UEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??1?$basic_iostream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??1?$basic_iostream@_WU?$char_traits@_W@std@@@std@@UEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??1?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??1?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAA@XZ",
        "msvcp140.dll",
    ),
    ("msvcp140", "??1_Locinfo@std@@QEAA@XZ", "msvcp140.dll"),
    ("msvcp140", "??1_Lockit@std@@QEAA@XZ", "msvcp140.dll"),
    ("msvcp140", "??1ios_base@std@@UEAA@XZ", "msvcp140.dll"),
    (
        "msvcp140",
        "??4?$_Yarn@D@std@@QEAAAEAV01@PEBD@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAH@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@H@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@I@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@J@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@M@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@PEBX@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@_K@Z",
        "msvcp140.dll",
    ),
    ("msvcp140", "??Bid@locale@std@@QEAA_KXZ", "msvcp140.dll"),
    (
        "msvcp140",
        "??_7?$basic_ios@DU?$char_traits@D@std@@@std@@6B@",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "??_7?$basic_ios@_WU?$char_traits@_W@std@@@std@@6B@",
        "msvcp140.dll",
    ),
    ("msvcp140", "??_7ios_base@std@@6B@", "msvcp140.dll"),
    (
        "msvcp140",
        "?_Getcat@?$codecvt@DDU_Mbstatet@@@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Getcat@?$ctype@_W@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Gninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ",
        "msvcp140.dll",
    ),
    ("msvcp140", "?_Id_cnt@id@locale@std@@0HA", "msvcp140.dll"),
    (
        "msvcp140",
        "?_Init@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Ios_base_dtor@ios_base@std@@CAXPEAV12@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Lock@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAAXXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Makeloc@_Locimp@locale@std@@CAPEAV123@AEBV_Locinfo@3@HPEAV123@PEBV23@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_New_Locimp@_Locimp@locale@std@@CAPEAV123@_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Osfx@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Osfx@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Pninc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@IEAAPEA_WXZ",
        "msvcp140.dll",
    ),
    ("msvcp140", "?_Random_device@std@@YAIXZ", "msvcp140.dll"),
    ("msvcp140", "?_Syserror_map@std@@YAPEBDH@Z", "msvcp140.dll"),
    ("msvcp140", "?_Throw_C_error@std@@YAXH@Z", "msvcp140.dll"),
    (
        "msvcp140",
        "?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Unlock@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@UEAAXXZ",
        "msvcp140.dll",
    ),
    ("msvcp140", "?_Winerror_map@std@@YAHH@Z", "msvcp140.dll"),
    ("msvcp140", "?_Xbad_alloc@std@@YAXXZ", "msvcp140.dll"),
    (
        "msvcp140",
        "?_Xbad_function_call@std@@YAXXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?_Xinvalid_argument@std@@YAXPEBD@Z",
        "msvcp140.dll",
    ),
    ("msvcp140", "?_Xlength_error@std@@YAXPEBD@Z", "msvcp140.dll"),
    ("msvcp140", "?_Xout_of_range@std@@YAXPEBD@Z", "msvcp140.dll"),
    (
        "msvcp140",
        "?_Xruntime_error@std@@YAXPEBD@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?always_noconv@codecvt_base@std@@QEBA_NXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?classic@locale@std@@SAAEBV12@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?clear@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?flush@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?flush@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV12@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?getloc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEBA?AVlocale@2@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?getloc@ios_base@std@@QEBA?AVlocale@2@XZ",
        "msvcp140.dll",
    ),
    ("msvcp140", "?good@ios_base@std@@QEBA_NXZ", "msvcp140.dll"),
    (
        "msvcp140",
        "?id@?$codecvt@DDU_Mbstatet@@@std@@2V0locale@2@A",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?id@?$ctype@_W@std@@2V0locale@2@A",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?imbue@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAA?AVlocale@2@AEBV32@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?imbue@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAXAEBVlocale@2@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?in@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?out@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?read@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEAD_J@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@V?$fpos@U_Mbstatet@@@2@@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@_JH@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?setbuf@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAPEAV12@PEA_W_J@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?setstate@?$basic_ios@_WU?$char_traits@_W@std@@@std@@QEAAXH_N@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?showmanyc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?sputc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHD@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?sputc@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@QEAAG_W@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?sync@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAHXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?tellg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?tellp@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?uflow@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAAGXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?uncaught_exception@std@@YA_NXZ",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?unshift@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEAD1AEAPEAD@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?widen@?$ctype@_W@std@@QEBA_WD@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?write@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEBD_J@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?xsgetn@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JPEA_W_J@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z",
        "msvcp140.dll",
    ),
    (
        "msvcp140",
        "?xsputn@?$basic_streambuf@_WU?$char_traits@_W@std@@@std@@MEAA_JPEB_W_J@Z",
        "msvcp140.dll",
    ),
    ("msvcp140", "_Mtx_destroy_in_situ", "msvcp140.dll"),
    ("msvcp140", "_Mtx_init_in_situ", "msvcp140.dll"),
    ("msvcp140", "_Mtx_lock", "msvcp140.dll"),
    ("msvcp140", "_Mtx_unlock", "msvcp140.dll"),
    ("msvcp140", "_Query_perf_counter", "msvcp140.dll"),
    ("msvcp140", "_Query_perf_frequency", "msvcp140.dll"),
    ("msvcp140", "_Xtime_get_ticks", "msvcp140.dll"),
];

#[cfg(test)]
mod tests {
    use super::{MSVC_FORWARDS, ROWS};
    use crate::imports::test_support;
    use crate::imports::{ImportKey, Key, Rule, RuleKind, key_matches, lookup};

    #[test]
    fn msvc_forwards_are_required_rows_that_exist() {
        for (dll, symbol, target) in MSVC_FORWARDS {
            let expected = Rule::RequiredSystemDll {
                dll: target,
                symbol,
            };
            for variant in [
                dll.to_owned(),
                format!("{dll}.dll"),
                dll.to_ascii_uppercase(),
                format!("{}.DLL", dll.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::SystemDll, "{variant}!{symbol}");
                assert_eq!(source.rule, expected, "{variant}!{symbol}");
            }
            // A required binding, not the optional `E_FAIL` stub: the title calls or dereferences each of these.
            assert!(
                test_support::system_export(target, symbol).is_some(),
                "{dll}!{symbol} is exported by this machine's {target}"
            );
        }
    }

    #[test]
    fn msvc_rows_are_exactly_the_reviewed_roster() {
        let mut expected: Vec<(&str, &str, Rule)> = MSVC_FORWARDS
            .iter()
            .map(|&(dll, symbol, target)| {
                (
                    dll,
                    symbol,
                    Rule::RequiredSystemDll {
                        dll: target,
                        symbol,
                    },
                )
            })
            .collect();
        expected.push((
            "vcruntime140",
            "_CxxThrowException",
            Rule::Hle(crate::crt::cxx_throw_exception as *const ()),
        ));
        expected.push((
            "vcruntime140",
            "_set_purecall_handler",
            Rule::Stub { ret: 0 },
        ));
        expected.push((
            "msvcp140",
            "?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z",
            Rule::Hle(crate::crt::fiopen_narrow as *const ()),
        ));
        expected.push((
            "msvcp140",
            "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z",
            Rule::Hle(crate::crt::fiopen_wide as *const ()),
        ));

        let rows: Vec<(&str, &str, Rule)> = ROWS
            .0
            .iter()
            .map(|row| match &row.key {
                Key::Name(symbol) => (row.dll, *symbol, row.rule),
                Key::Ordinal(_) => panic!("the MSVC runtime family has no ordinal rows"),
            })
            .collect();
        assert_eq!(
            rows, expected,
            "the MSVC runtime family holds exactly the reviewed rows, in order"
        );
    }

    #[test]
    fn msvc_purecall_handler_registration_is_a_counted_stub() {
        const VCRUNTIME: &str = "vcruntime140";

        let row = ROWS
            .0
            .iter()
            .find(|row| {
                row.dll == VCRUNTIME
                    && key_matches(&row.key, ImportKey::Name("_set_purecall_handler"))
            })
            .unwrap_or_else(|| panic!("{VCRUNTIME}!_set_purecall_handler has a row"));
        assert_eq!(row.rule, Rule::Stub { ret: 0 });

        for variant in [
            VCRUNTIME.to_owned(),
            format!("{VCRUNTIME}.dll"),
            VCRUNTIME.to_ascii_uppercase(),
            format!("{}.DLL", VCRUNTIME.to_ascii_uppercase()),
        ] {
            let source = lookup(&variant, ImportKey::Name("_set_purecall_handler"))
                .unwrap_or_else(|| panic!("{variant}!_set_purecall_handler resolves"));
            assert_eq!(source.kind, RuleKind::Stub, "{variant}");
            assert_eq!(source.rule, Rule::Stub { ret: 0 }, "{variant}");
        }
    }

    #[test]
    fn msvc_throw_binds_the_title_aware_entry_point() {
        const VCRUNTIME: &str = "vcruntime140";
        let expected = Rule::Hle(crate::crt::cxx_throw_exception as *const ());

        let row = ROWS
            .0
            .iter()
            .find(|row| {
                row.dll == VCRUNTIME && key_matches(&row.key, ImportKey::Name("_CxxThrowException"))
            })
            .unwrap_or_else(|| panic!("{VCRUNTIME}!_CxxThrowException has a row"));
        assert_eq!(row.rule, expected);

        for variant in [
            VCRUNTIME.to_owned(),
            format!("{VCRUNTIME}.dll"),
            VCRUNTIME.to_ascii_uppercase(),
            format!("{}.DLL", VCRUNTIME.to_ascii_uppercase()),
        ] {
            let source = lookup(&variant, ImportKey::Name("_CxxThrowException"))
                .unwrap_or_else(|| panic!("{variant}!_CxxThrowException resolves"));
            assert_eq!(source.kind, RuleKind::Hle, "{variant}");
            assert_eq!(source.rule, expected, "{variant}");
        }
    }

    #[test]
    fn msvc_kept_traps_have_no_rule() {
        // The two deliberate stops: the terminating paths. Both `_Fiopen` names bind as HLE in `crt.rs`.
        for (dll, symbol) in [
            ("vcruntime140", "__std_terminate"),
            ("vcruntime140", "_purecall"),
        ] {
            for variant in [
                dll.to_owned(),
                format!("{dll}.dll"),
                dll.to_ascii_uppercase(),
                format!("{}.DLL", dll.to_ascii_uppercase()),
            ] {
                assert_eq!(
                    lookup(&variant, ImportKey::Name(symbol)),
                    None,
                    "{variant}!{symbol} must keep the unknown-import trap"
                );
            }
        }
    }
}
