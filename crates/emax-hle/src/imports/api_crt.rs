//! Rows for the Universal C runtime API-set contracts (`api-ms-win-crt-*`), the census family `api_set_crt`. Every
//! row's DLL starts with `api-ms-win-crt-`; `family_ownership` in `mod.rs` checks it.

use super::{ImportRule, Key, Rule, RuleTable};

pub(super) static ROWS: RuleTable = RuleTable(&[
    // The MSVC startup runtime (`2026-12-02-phase1-boot-startup-imports-design.md`): `mainCRTStartup` →
    // `pre_c_initialization` → `_initterm_e`/`_initterm` passes through to the process's own UCRT. Every row is
    // required because these functions return `void` or a pointer the caller dereferences, so the optional `E_FAIL`
    // stub would read as success. The terminating paths stay out of the table (their tests are the negative
    // controls); the slice-F file rows bind as HLE in `crt.rs`.
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_initterm_e"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_initterm_e",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_initterm"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_initterm",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_get_narrow_winmain_command_line"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_get_narrow_winmain_command_line",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_get_wide_winmain_command_line"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_get_wide_winmain_command_line",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_errno"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_errno",
        },
    },
    // Counted stubs for host-shared startup state (`2026-12-02-phase1-boot-startup-imports-design.md`): the app type
    // would make shared-CRT reports modal, the two atexit registrations would enter the host's exit table (which
    // nothing runs while `exit`/`quick_exit` trap), a second thread-local callback registration calls `terminate`.
    // Each returns zero. The process exception filter row lives in `api_core.rs`.
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_set_app_type"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_crt_atexit"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_crt_at_quick_exit"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_register_thread_local_exe_atexit_callback"),
        rule: Rule::Stub { ret: 0 },
    },
    // CRT heap and startup state setters (`2026-12-02-phase1-boot-startup-imports-design.md`): the process heap lives
    // outside the title-memory registry by design, the host installs no new handler, and the stdio/locale rows only
    // validate or read startup state. Each export is required because its result is a pointer or status the caller
    // uses.
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("malloc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "malloc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("calloc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "calloc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("realloc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "realloc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("free"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "free",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_aligned_malloc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_aligned_malloc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_aligned_free"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_aligned_free",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_callnewh"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_callnewh",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_set_new_mode"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_set_new_mode",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_query_new_mode"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_query_new_mode",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("_set_fmode"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_set_fmode",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__p__commode"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__p__commode",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-locale-l1-1-0",
        key: Key::Name("_configthreadlocale"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_configthreadlocale",
        },
    },
    // Numeric conversions read or write caller buffers only; none opens a file or reads host state.
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("_itoa"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_itoa",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("_strtoi64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_strtoi64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("_strtoui64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_strtoui64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("atof"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "atof",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("atoi"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "atoi",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("atoll"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "atoll",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("strtod"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strtod",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("strtof"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strtof",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("strtol"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strtol",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("strtoll"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strtoll",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("strtoul"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strtoul",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-convert-l1-1-0",
        key: Key::Name("strtoull"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strtoull",
        },
    },
    // The FILE* lock pair operates on the standard streams, the only ones a title can hold before slice F.
    ImportRule {
        dll: "api-ms-win-crt-filesystem-l1-1-0",
        key: Key::Name("_lock_file"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_lock_file",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-filesystem-l1-1-0",
        key: Key::Name("_unlock_file"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_unlock_file",
        },
    },
    // `localeconv` reads the process locale data the startup runtime already shares; it opens no file.
    ImportRule {
        dll: "api-ms-win-crt-locale-l1-1-0",
        key: Key::Name("localeconv"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "localeconv",
        },
    },
    // Arithmetic on caller values; the shared math-error handler registration stays a stub, so no callback crosses.
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("_dtest"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_dtest",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("_fdsign"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_fdsign",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("_fdtest"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_fdtest",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("acos"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "acos",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("acosf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "acosf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("asin"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "asin",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("asinf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "asinf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("atan"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "atan",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("atan2"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "atan2",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("atan2f"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "atan2f",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("atanf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "atanf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("cbrtf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "cbrtf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("ceilf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "ceilf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("cos"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "cos",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("cosf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "cosf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("erff"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "erff",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("exp"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "exp",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("exp2"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "exp2",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("exp2f"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "exp2f",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("expf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "expf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("fmod"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fmod",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("fmodf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fmodf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("log"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "log",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("log10f"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "log10f",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("log2"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "log2",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("log2f"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "log2f",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("logf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "logf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("lroundf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "lroundf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("modf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "modf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("modff"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "modff",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("nextafterf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "nextafterf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("nexttowardf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "nexttowardf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("pow"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "pow",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("powf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "powf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("remainderf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "remainderf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("sin"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "sin",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("sinf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "sinf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("sinhf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "sinhf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("tan"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "tan",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("tanf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "tanf",
        },
    },
    // The onexit table calls operate on caller-owned memory, and the errno accessors are the calling thread's own slot.
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_get_errno"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_get_errno",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_initialize_onexit_table"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_initialize_onexit_table",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_register_onexit_function"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_register_onexit_function",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_set_errno"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_set_errno",
        },
    },
    // Before slice F only the standard streams existed, and the formatting family touches caller buffers; the host
    // pipes capture output.
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__acrt_iob_func"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__acrt_iob_func",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vfprintf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vfprintf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vfwprintf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vfwprintf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vsnwprintf_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vsnwprintf_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vsprintf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vsprintf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vsprintf_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vsprintf_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vsscanf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vsscanf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vswprintf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vswprintf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vswprintf_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vswprintf_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__stdio_common_vswscanf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__stdio_common_vswscanf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("_fseeki64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_fseeki64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("_get_stream_buffer_pointers"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_get_stream_buffer_pointers",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fflush"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fflush",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fgetc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fgetc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fgetpos"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fgetpos",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fputc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fputc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fread"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fread",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fseek"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fseek",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fsetpos"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fsetpos",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("ftell"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "ftell",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fwrite"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "fwrite",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("rewind"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "rewind",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("setvbuf"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "setvbuf",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("ungetc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "ungetc",
        },
    },
    // Caller buffers only; the security-enhanced variants fail fast inside the shared CRT on a bad parameter, which the A5 table accepts.
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("_stricmp"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_stricmp",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("_strnicmp"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_strnicmp",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("_wcsicoll"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_wcsicoll",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("_wcsnicmp"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_wcsnicmp",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("isalnum"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "isalnum",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("isalpha"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "isalpha",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("isdigit"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "isdigit",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("islower"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "islower",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("isspace"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "isspace",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("isxdigit"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "isxdigit",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strcat"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strcat",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strcat_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strcat_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strcmp"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strcmp",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strcpy"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strcpy",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strcpy_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strcpy_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strcspn"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strcspn",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strlen"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strlen",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strncat"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strncat",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strncmp"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strncmp",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strncpy"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strncpy",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strncpy_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strncpy_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strpbrk"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strpbrk",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strtok"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strtok",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("strtok_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strtok_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("tolower"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "tolower",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("toupper"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "toupper",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("wcscat_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "wcscat_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("wcscmp"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "wcscmp",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("wcscoll"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "wcscoll",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("wcslen"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "wcslen",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-string-l1-1-0",
        key: Key::Name("wcsncpy"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "wcsncpy",
        },
    },
    // Conversions fill caller structs and buffers from the clock; none opens a file.
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("_difftime64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_difftime64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("_ftime64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_ftime64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("_gmtime64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_gmtime64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("_gmtime64_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_gmtime64_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("_localtime64_s"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_localtime64_s",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("_mkgmtime64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_mkgmtime64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("_mktime64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_mktime64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("_time64"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_time64",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-time-l1-1-0",
        key: Key::Name("strftime"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "strftime",
        },
    },
    // Sorts and searches touch caller arrays, and the rand state is shared but harmless to the host.
    ImportRule {
        dll: "api-ms-win-crt-utility-l1-1-0",
        key: Key::Name("bsearch"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "bsearch",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-utility-l1-1-0",
        key: Key::Name("qsort"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "qsort",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-utility-l1-1-0",
        key: Key::Name("rand"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "rand",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-utility-l1-1-0",
        key: Key::Name("srand"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "srand",
        },
    },
    // The title-owned argv (`crt.rs`): the process's own startup state describes the host, so these entry points
    // rebuild `argc`/`argv` from the published title path and the launcher's `--` suffix. The addresses are the `crt`
    // module's, never ucrtbase's.
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_configure_narrow_argv"),
        rule: Rule::Hle(crate::crt::configure_narrow_argv as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("__p___argc"),
        rule: Rule::Hle(crate::crt::p_argc as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("__p___argv"),
        rule: Rule::Hle(crate::crt::p_argv as *const ()),
    },
    // The slice-F file rows (`crt.rs`, `2026-12-04-phase1-file-io-design.md` goal 8): every stream open, close and
    // delete goes through the loader's published file hooks, so the overlay or read-only policy applies to a title's
    // stdio and iostream access exactly as it does to its direct file calls. `fwrite` and the rest of the data path
    // stay UCRT forwards.
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fopen"),
        rule: Rule::Hle(crate::crt::fopen as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("_wfopen"),
        rule: Rule::Hle(crate::crt::_wfopen as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("fclose"),
        rule: Rule::Hle(crate::crt::fclose as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-crt-filesystem-l1-1-0",
        key: Key::Name("remove"),
        rule: Rule::Hle(crate::crt::remove as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-crt-filesystem-l1-1-0",
        key: Key::Name("_wstat64"),
        rule: Rule::Hle(crate::crt::_wstat64 as *const ()),
    },
    // Shared-state registrations this slice counts instead of forwarding (`2026-12-02-phase1-boot-startup-imports-design.md`):
    // the narrow environment initializer would expose the host's environment, and both handler registrations would
    // install a guest callback in shared CRT state. Each returns zero.
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_initialize_narrow_environment"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-crt-math-l1-1-0",
        key: Key::Name("__setusermatherr"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_set_invalid_parameter_handler"),
        rule: Rule::Stub { ret: 0 },
    },
]);

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::ROWS;
    use crate::crt;
    use crate::imports::test_support;
    use crate::imports::{ImportKey, Rule, RuleKind, key_matches, lookup};
    use crate::imports::{Key, RuleSource};

    /// The reviewed CRT startup roster: runtime, heap, stdio and locale contracts, exact symbols, and the same-named
    /// `ucrtbase.dll` export.
    const CRT_PASSTHROUGH: [(&str, &str); 17] = [
        ("api-ms-win-crt-runtime-l1-1-0", "_initterm_e"),
        ("api-ms-win-crt-runtime-l1-1-0", "_initterm"),
        (
            "api-ms-win-crt-runtime-l1-1-0",
            "_get_narrow_winmain_command_line",
        ),
        (
            "api-ms-win-crt-runtime-l1-1-0",
            "_get_wide_winmain_command_line",
        ),
        ("api-ms-win-crt-runtime-l1-1-0", "_errno"),
        // The process heap, outside the title-memory registry by design.
        ("api-ms-win-crt-heap-l1-1-0", "malloc"),
        ("api-ms-win-crt-heap-l1-1-0", "calloc"),
        ("api-ms-win-crt-heap-l1-1-0", "realloc"),
        ("api-ms-win-crt-heap-l1-1-0", "free"),
        ("api-ms-win-crt-heap-l1-1-0", "_aligned_malloc"),
        ("api-ms-win-crt-heap-l1-1-0", "_aligned_free"),
        // New-handler state; the host installs none.
        ("api-ms-win-crt-heap-l1-1-0", "_callnewh"),
        ("api-ms-win-crt-heap-l1-1-0", "_set_new_mode"),
        ("api-ms-win-crt-heap-l1-1-0", "_query_new_mode"),
        // The default file mode and commode state; neither opens a file.
        ("api-ms-win-crt-stdio-l1-1-0", "_set_fmode"),
        ("api-ms-win-crt-stdio-l1-1-0", "__p__commode"),
        // The calling thread's locale flag; startup queries it with 0.
        ("api-ms-win-crt-locale-l1-1-0", "_configthreadlocale"),
    ];

    /// The reviewed CRT startup stubs: registrations into host-shared startup state that must never reach the process's
    /// UCRT. Each returns zero.
    const CRT_STUBS: [(&str, &str); 4] = [
        ("api-ms-win-crt-runtime-l1-1-0", "_set_app_type"),
        ("api-ms-win-crt-runtime-l1-1-0", "_crt_atexit"),
        ("api-ms-win-crt-runtime-l1-1-0", "_crt_at_quick_exit"),
        (
            "api-ms-win-crt-runtime-l1-1-0",
            "_register_thread_local_exe_atexit_callback",
        ),
    ];

    /// The reviewed CRT forwards: every listed `api_set_crt` trapping row this slice forwards, minus the terminating
    /// names, the file rows `crt.rs` binds as HLE, the HLE argv rows and the shared-state stubs. Each forwards to the
    /// same-named `ucrtbase.dll` export.
    const CRT_FORWARDS: [(&str, &str); 127] = [
        // Numeric conversions read or write caller buffers only.
        ("api-ms-win-crt-convert-l1-1-0", "_itoa"),
        ("api-ms-win-crt-convert-l1-1-0", "_strtoi64"),
        ("api-ms-win-crt-convert-l1-1-0", "_strtoui64"),
        ("api-ms-win-crt-convert-l1-1-0", "atof"),
        ("api-ms-win-crt-convert-l1-1-0", "atoi"),
        ("api-ms-win-crt-convert-l1-1-0", "atoll"),
        ("api-ms-win-crt-convert-l1-1-0", "strtod"),
        ("api-ms-win-crt-convert-l1-1-0", "strtof"),
        ("api-ms-win-crt-convert-l1-1-0", "strtol"),
        ("api-ms-win-crt-convert-l1-1-0", "strtoll"),
        ("api-ms-win-crt-convert-l1-1-0", "strtoul"),
        ("api-ms-win-crt-convert-l1-1-0", "strtoull"),
        // The FILE* lock pair serves the standard streams, the only ones a title can hold before slice F.
        ("api-ms-win-crt-filesystem-l1-1-0", "_lock_file"),
        ("api-ms-win-crt-filesystem-l1-1-0", "_unlock_file"),
        // The locale data the startup runtime already shares; no file opens.
        ("api-ms-win-crt-locale-l1-1-0", "localeconv"),
        // Arithmetic on caller values; the shared math-error handler registration stays a stub.
        ("api-ms-win-crt-math-l1-1-0", "_dtest"),
        ("api-ms-win-crt-math-l1-1-0", "_fdsign"),
        ("api-ms-win-crt-math-l1-1-0", "_fdtest"),
        ("api-ms-win-crt-math-l1-1-0", "acos"),
        ("api-ms-win-crt-math-l1-1-0", "acosf"),
        ("api-ms-win-crt-math-l1-1-0", "asin"),
        ("api-ms-win-crt-math-l1-1-0", "asinf"),
        ("api-ms-win-crt-math-l1-1-0", "atan"),
        ("api-ms-win-crt-math-l1-1-0", "atan2"),
        ("api-ms-win-crt-math-l1-1-0", "atan2f"),
        ("api-ms-win-crt-math-l1-1-0", "atanf"),
        ("api-ms-win-crt-math-l1-1-0", "cbrtf"),
        ("api-ms-win-crt-math-l1-1-0", "ceilf"),
        ("api-ms-win-crt-math-l1-1-0", "cos"),
        ("api-ms-win-crt-math-l1-1-0", "cosf"),
        ("api-ms-win-crt-math-l1-1-0", "erff"),
        ("api-ms-win-crt-math-l1-1-0", "exp"),
        ("api-ms-win-crt-math-l1-1-0", "exp2"),
        ("api-ms-win-crt-math-l1-1-0", "exp2f"),
        ("api-ms-win-crt-math-l1-1-0", "expf"),
        ("api-ms-win-crt-math-l1-1-0", "fmod"),
        ("api-ms-win-crt-math-l1-1-0", "fmodf"),
        ("api-ms-win-crt-math-l1-1-0", "log"),
        ("api-ms-win-crt-math-l1-1-0", "log10f"),
        ("api-ms-win-crt-math-l1-1-0", "log2"),
        ("api-ms-win-crt-math-l1-1-0", "log2f"),
        ("api-ms-win-crt-math-l1-1-0", "logf"),
        ("api-ms-win-crt-math-l1-1-0", "lroundf"),
        ("api-ms-win-crt-math-l1-1-0", "modf"),
        ("api-ms-win-crt-math-l1-1-0", "modff"),
        ("api-ms-win-crt-math-l1-1-0", "nextafterf"),
        ("api-ms-win-crt-math-l1-1-0", "nexttowardf"),
        ("api-ms-win-crt-math-l1-1-0", "pow"),
        ("api-ms-win-crt-math-l1-1-0", "powf"),
        ("api-ms-win-crt-math-l1-1-0", "remainderf"),
        ("api-ms-win-crt-math-l1-1-0", "sin"),
        ("api-ms-win-crt-math-l1-1-0", "sinf"),
        ("api-ms-win-crt-math-l1-1-0", "sinhf"),
        ("api-ms-win-crt-math-l1-1-0", "tan"),
        ("api-ms-win-crt-math-l1-1-0", "tanf"),
        // The onexit tables are caller-owned memory, and the errno accessors are the calling thread's own slot.
        ("api-ms-win-crt-runtime-l1-1-0", "_get_errno"),
        ("api-ms-win-crt-runtime-l1-1-0", "_initialize_onexit_table"),
        ("api-ms-win-crt-runtime-l1-1-0", "_register_onexit_function"),
        ("api-ms-win-crt-runtime-l1-1-0", "_set_errno"),
        // Before slice F only the standard streams exist; the formatting family touches caller buffers, and the host
        // pipes bound title output.
        ("api-ms-win-crt-stdio-l1-1-0", "__acrt_iob_func"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vfprintf"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vfwprintf"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vsnwprintf_s"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vsprintf"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vsprintf_s"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vsscanf"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vswprintf"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vswprintf_s"),
        ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vswscanf"),
        ("api-ms-win-crt-stdio-l1-1-0", "_fseeki64"),
        ("api-ms-win-crt-stdio-l1-1-0", "_get_stream_buffer_pointers"),
        ("api-ms-win-crt-stdio-l1-1-0", "fflush"),
        ("api-ms-win-crt-stdio-l1-1-0", "fgetc"),
        ("api-ms-win-crt-stdio-l1-1-0", "fgetpos"),
        ("api-ms-win-crt-stdio-l1-1-0", "fputc"),
        ("api-ms-win-crt-stdio-l1-1-0", "fread"),
        ("api-ms-win-crt-stdio-l1-1-0", "fseek"),
        ("api-ms-win-crt-stdio-l1-1-0", "fsetpos"),
        ("api-ms-win-crt-stdio-l1-1-0", "ftell"),
        ("api-ms-win-crt-stdio-l1-1-0", "fwrite"),
        ("api-ms-win-crt-stdio-l1-1-0", "rewind"),
        ("api-ms-win-crt-stdio-l1-1-0", "setvbuf"),
        ("api-ms-win-crt-stdio-l1-1-0", "ungetc"),
        // Caller buffers; the security-enhanced variants fail fast inside the shared CRT on a bad parameter, which the
        // A5 decision table accepts.
        ("api-ms-win-crt-string-l1-1-0", "_stricmp"),
        ("api-ms-win-crt-string-l1-1-0", "_strnicmp"),
        ("api-ms-win-crt-string-l1-1-0", "_wcsicoll"),
        ("api-ms-win-crt-string-l1-1-0", "_wcsnicmp"),
        ("api-ms-win-crt-string-l1-1-0", "isalnum"),
        ("api-ms-win-crt-string-l1-1-0", "isalpha"),
        ("api-ms-win-crt-string-l1-1-0", "isdigit"),
        ("api-ms-win-crt-string-l1-1-0", "islower"),
        ("api-ms-win-crt-string-l1-1-0", "isspace"),
        ("api-ms-win-crt-string-l1-1-0", "isxdigit"),
        ("api-ms-win-crt-string-l1-1-0", "strcat"),
        ("api-ms-win-crt-string-l1-1-0", "strcat_s"),
        ("api-ms-win-crt-string-l1-1-0", "strcmp"),
        ("api-ms-win-crt-string-l1-1-0", "strcpy"),
        ("api-ms-win-crt-string-l1-1-0", "strcpy_s"),
        ("api-ms-win-crt-string-l1-1-0", "strcspn"),
        ("api-ms-win-crt-string-l1-1-0", "strlen"),
        ("api-ms-win-crt-string-l1-1-0", "strncat"),
        ("api-ms-win-crt-string-l1-1-0", "strncmp"),
        ("api-ms-win-crt-string-l1-1-0", "strncpy"),
        ("api-ms-win-crt-string-l1-1-0", "strncpy_s"),
        ("api-ms-win-crt-string-l1-1-0", "strpbrk"),
        ("api-ms-win-crt-string-l1-1-0", "strtok"),
        ("api-ms-win-crt-string-l1-1-0", "strtok_s"),
        ("api-ms-win-crt-string-l1-1-0", "tolower"),
        ("api-ms-win-crt-string-l1-1-0", "toupper"),
        ("api-ms-win-crt-string-l1-1-0", "wcscat_s"),
        ("api-ms-win-crt-string-l1-1-0", "wcscmp"),
        ("api-ms-win-crt-string-l1-1-0", "wcscoll"),
        ("api-ms-win-crt-string-l1-1-0", "wcslen"),
        ("api-ms-win-crt-string-l1-1-0", "wcsncpy"),
        // Conversions fill caller structs from the clock; no file opens.
        ("api-ms-win-crt-time-l1-1-0", "_difftime64"),
        ("api-ms-win-crt-time-l1-1-0", "_ftime64"),
        ("api-ms-win-crt-time-l1-1-0", "_gmtime64"),
        ("api-ms-win-crt-time-l1-1-0", "_gmtime64_s"),
        ("api-ms-win-crt-time-l1-1-0", "_localtime64_s"),
        ("api-ms-win-crt-time-l1-1-0", "_mkgmtime64"),
        ("api-ms-win-crt-time-l1-1-0", "_mktime64"),
        ("api-ms-win-crt-time-l1-1-0", "_time64"),
        ("api-ms-win-crt-time-l1-1-0", "strftime"),
        // Sorts and searches touch caller arrays; the rand state is shared but harmless to the host.
        ("api-ms-win-crt-utility-l1-1-0", "bsearch"),
        ("api-ms-win-crt-utility-l1-1-0", "qsort"),
        ("api-ms-win-crt-utility-l1-1-0", "rand"),
        ("api-ms-win-crt-utility-l1-1-0", "srand"),
    ];

    /// The title-owned argv entry points this slice binds as HLE, in the order the rows appear in `ROWS`.
    const CRT_HLE_ARGV: [(&str, &str); 3] = [
        ("api-ms-win-crt-runtime-l1-1-0", "_configure_narrow_argv"),
        ("api-ms-win-crt-runtime-l1-1-0", "__p___argc"),
        ("api-ms-win-crt-runtime-l1-1-0", "__p___argv"),
    ];

    /// The slice-F file rows this slice binds as HLE in `crt.rs`, in the order the rows appear in `ROWS`.
    const CRT_HLE_FILES: [(&str, &str); 5] = [
        ("api-ms-win-crt-stdio-l1-1-0", "fopen"),
        ("api-ms-win-crt-stdio-l1-1-0", "_wfopen"),
        ("api-ms-win-crt-stdio-l1-1-0", "fclose"),
        ("api-ms-win-crt-filesystem-l1-1-0", "remove"),
        ("api-ms-win-crt-filesystem-l1-1-0", "_wstat64"),
    ];

    /// The shared-state registrations this slice counts, in the order the rows appear in `ROWS`.
    const CRT_SHARED_STUBS: [(&str, &str); 3] = [
        (
            "api-ms-win-crt-runtime-l1-1-0",
            "_initialize_narrow_environment",
        ),
        ("api-ms-win-crt-math-l1-1-0", "__setusermatherr"),
        (
            "api-ms-win-crt-runtime-l1-1-0",
            "_set_invalid_parameter_handler",
        ),
    ];

    #[test]
    fn crt_passthrough_rows_resolve_to_the_same_ucrtbase_export() {
        for (contract, symbol) in CRT_PASSTHROUGH {
            let expected = Rule::RequiredSystemDll {
                dll: "ucrtbase.dll",
                symbol,
            };
            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::SystemDll, "{variant}!{symbol}");
                assert_eq!(source.rule, expected, "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn crt_forwards_are_required_ucrtbase_rows_that_exist() {
        for (contract, symbol) in CRT_FORWARDS {
            let expected = Rule::RequiredSystemDll {
                dll: "ucrtbase.dll",
                symbol,
            };
            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::SystemDll, "{variant}!{symbol}");
                assert_eq!(source.rule, expected, "{variant}!{symbol}");
            }
            // A required binding, not the optional `E_FAIL` stub: the title calls each of these as a real function.
            assert!(
                test_support::system_export("ucrtbase.dll", symbol).is_some(),
                "{contract}!{symbol} is exported by this machine's ucrtbase"
            );
            // The row must spell the contract exactly, without the `.dll` suffix, so no alias can answer it.
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(row.rule, expected, "{contract}!{symbol}");
        }
    }

    #[test]
    fn crt_contract_rows_are_exactly_the_reviewed_roster() {
        // Every contract that carries a reviewed row, in the order the rows appear in `ROWS`.
        const CONTRACTS: [&str; 10] = [
            "api-ms-win-crt-runtime-l1-1-0",
            "api-ms-win-crt-heap-l1-1-0",
            "api-ms-win-crt-stdio-l1-1-0",
            "api-ms-win-crt-locale-l1-1-0",
            "api-ms-win-crt-convert-l1-1-0",
            "api-ms-win-crt-filesystem-l1-1-0",
            "api-ms-win-crt-math-l1-1-0",
            "api-ms-win-crt-string-l1-1-0",
            "api-ms-win-crt-time-l1-1-0",
            "api-ms-win-crt-utility-l1-1-0",
        ];

        let row_contracts: BTreeSet<&str> = ROWS
            .0
            .iter()
            .map(|row| row.dll)
            .filter(|dll| dll.starts_with("api-ms-win-crt-"))
            .collect();
        let reviewed_contracts: BTreeSet<&str> = CONTRACTS.into_iter().collect();
        assert_eq!(
            row_contracts, reviewed_contracts,
            "every api-ms-win-crt-* contract in ROWS is a reviewed contract"
        );

        let mut expected: Vec<(&str, &str, RuleKind)> = Vec::new();
        for contract in CONTRACTS {
            for (row_contract, symbol) in CRT_PASSTHROUGH {
                if row_contract == contract {
                    expected.push((row_contract, symbol, RuleKind::SystemDll));
                }
            }
            for (row_contract, symbol) in CRT_STUBS {
                if row_contract == contract {
                    expected.push((row_contract, symbol, RuleKind::Stub));
                }
            }
        }
        // The startup rosters keep their rows first, then every reviewed forward in its reviewed order.
        for (contract, symbol) in CRT_FORWARDS {
            expected.push((contract, symbol, RuleKind::SystemDll));
        }
        // The title-owned argv and the shared-state stubs follow the forwards in `ROWS`.
        for (contract, symbol) in CRT_HLE_ARGV {
            expected.push((contract, symbol, RuleKind::Hle));
        }
        for (contract, symbol) in CRT_HLE_FILES {
            expected.push((contract, symbol, RuleKind::Hle));
        }
        for (contract, symbol) in CRT_SHARED_STUBS {
            expected.push((contract, symbol, RuleKind::Stub));
        }

        let rows: Vec<(&str, &str, RuleKind)> = ROWS
            .0
            .iter()
            .filter_map(|row| match &row.key {
                Key::Name(symbol) if CONTRACTS.contains(&row.dll) => {
                    Some((row.dll, *symbol, RuleSource::of(row.rule).kind))
                }
                Key::Name(_) => None,
                Key::Ordinal(_) => panic!("the CRT contract family has no ordinal rows"),
            })
            .collect();
        assert_eq!(
            rows, expected,
            "the CRT contracts hold exactly the reviewed rows, in order"
        );

        for (contract, symbol) in CRT_PASSTHROUGH {
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(
                row.rule,
                Rule::RequiredSystemDll {
                    dll: "ucrtbase.dll",
                    symbol,
                },
                "{contract}!{symbol} forwards to the same-named ucrtbase export"
            );
        }
        for (contract, symbol) in CRT_STUBS {
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(
                row.rule,
                Rule::Stub { ret: 0 },
                "{contract}!{symbol} is a counted stub returning zero"
            );
        }
        for (contract, symbol) in CRT_HLE_ARGV {
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert!(
                matches!(row.rule, Rule::Hle(_)),
                "{contract}!{symbol} binds a title-owned entry point"
            );
        }
        for (contract, symbol) in CRT_HLE_FILES {
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert!(
                matches!(row.rule, Rule::Hle(_)),
                "{contract}!{symbol} binds the file entry point in `crt.rs`"
            );
        }
        for (contract, symbol) in CRT_SHARED_STUBS {
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(
                row.rule,
                Rule::Stub { ret: 0 },
                "{contract}!{symbol} is a counted stub returning zero"
            );
        }
    }

    #[test]
    fn crt_argv_rows_bind_the_title_owned_entry_points() {
        const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0";

        for (symbol, address) in [
            (
                "_configure_narrow_argv",
                crt::configure_narrow_argv as *const (),
            ),
            ("__p___argc", crt::p_argc as *const ()),
            ("__p___argv", crt::p_argv as *const ()),
        ] {
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == RUNTIME && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{RUNTIME}!{symbol} has a row"));
            assert_eq!(row.rule, Rule::Hle(address), "{RUNTIME}!{symbol}");

            for variant in [
                RUNTIME.to_owned(),
                format!("{RUNTIME}.dll"),
                RUNTIME.to_ascii_uppercase(),
                format!("{}.DLL", RUNTIME.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::Hle, "{variant}!{symbol}");
                assert_eq!(source.rule, Rule::Hle(address), "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn crt_shared_state_registrations_are_counted_stubs() {
        for (contract, symbol) in [
            (
                "api-ms-win-crt-runtime-l1-1-0",
                "_initialize_narrow_environment",
            ),
            ("api-ms-win-crt-math-l1-1-0", "__setusermatherr"),
            (
                "api-ms-win-crt-runtime-l1-1-0",
                "_set_invalid_parameter_handler",
            ),
        ] {
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(row.rule, Rule::Stub { ret: 0 }, "{contract}!{symbol}");

            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::Stub, "{variant}!{symbol}");
                assert_eq!(source.rule, Rule::Stub { ret: 0 }, "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn crt_startup_registrations_are_counted_stubs_returning_zero() {
        const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0";

        // The process exception filter stub is the same kind of registration; its row and test live in `api_core.rs`.
        for (contract, symbol) in [
            (RUNTIME, "_set_app_type"),
            (RUNTIME, "_crt_atexit"),
            (RUNTIME, "_crt_at_quick_exit"),
            (RUNTIME, "_register_thread_local_exe_atexit_callback"),
        ] {
            // The row must spell the contract exactly, without the `.dll` suffix, so a wildcard or alias cannot answer
            // a registration that would change the shared host state.
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(row.rule, Rule::Stub { ret: 0 }, "{contract}!{symbol}");

            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::Stub, "{variant}!{symbol}");
                assert_eq!(source.rule, Rule::Stub { ret: 0 }, "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn crt_kept_traps_have_no_rule() {
        // The nine deliberate stops: the terminating names. The slice-F file rows bind as HLE in `crt.rs` instead.
        for (contract, symbol) in [
            ("api-ms-win-crt-runtime-l1-1-0", "exit"),
            ("api-ms-win-crt-runtime-l1-1-0", "_exit"),
            ("api-ms-win-crt-runtime-l1-1-0", "_cexit"),
            ("api-ms-win-crt-runtime-l1-1-0", "_c_exit"),
            ("api-ms-win-crt-runtime-l1-1-0", "abort"),
            ("api-ms-win-crt-runtime-l1-1-0", "terminate"),
            ("api-ms-win-crt-runtime-l1-1-0", "_seh_filter_exe"),
            ("api-ms-win-crt-runtime-l1-1-0", "_invalid_parameter_noinfo"),
            (
                "api-ms-win-crt-runtime-l1-1-0",
                "_invalid_parameter_noinfo_noreturn",
            ),
        ] {
            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                assert_eq!(
                    lookup(&variant, ImportKey::Name(symbol)),
                    None,
                    "{variant}!{symbol} must keep the unknown-import trap"
                );
            }
        }

        // The table matches a name only under its own contract and spelling, and never an ordinal.
        for (dll, key) in [
            ("ucrtbase", ImportKey::Name("_initterm_e")),
            ("api-ms-win-crt-heap-l1-1-0", ImportKey::Name("_initterm_e")),
            (
                "api-ms-win-crt-runtime-l1-1-1",
                ImportKey::Name("_initterm_e"),
            ),
            (
                "api-ms-win-crt-runtime-l1-1-0",
                ImportKey::Name("_INITTERM_E"),
            ),
            ("api-ms-win-crt-runtime-l1-1-0", ImportKey::Ordinal(1)),
        ] {
            assert_eq!(lookup(dll, key), None, "{dll}!{key:?}");
        }
    }

    #[test]
    fn crt_terminating_and_bypassing_functions_have_no_rule() {
        const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0";
        for symbol in [
            // The process-ending paths: a trap already yields a terminal frame naming the import.
            "exit",
            "_exit",
            "_Exit",
            "quick_exit",
            "_cexit",
            "_c_exit",
            "abort",
            "terminate",
            "_seh_filter_exe",
            "_invalid_parameter_noinfo",
            "_invalid_parameter_noinfo_noreturn",
            "_set_abort_behavior",
            "signal",
            "raise",
            "system",
            "_wsystem",
            "_beginthread",
            "_beginthreadex",
            "_execute_onexit_table",
        ] {
            assert_eq!(
                lookup(RUNTIME, ImportKey::Name(symbol)),
                None,
                "{RUNTIME}!{symbol} must keep the unknown-import trap"
            );
        }
        for (contract, symbol) in [
            ("api-ms-win-crt-stdio-l1-1-0", "_wsopen_s"),
            ("api-ms-win-crt-stdio-l1-1-0", "_open"),
            ("api-ms-win-crt-stdio-l1-1-0", "_read"),
            ("api-ms-win-crt-filesystem-l1-1-0", "_wremove"),
            ("api-ms-win-crt-filesystem-l1-1-0", "_wmkdir"),
            ("api-ms-win-crt-filesystem-l1-1-0", "_access"),
            ("api-ms-win-crt-filesystem-l1-1-0", "_wfindfirst64i32"),
            ("api-ms-win-crt-environment-l1-1-0", "getenv"),
            ("api-ms-win-crt-environment-l1-1-0", "_wgetenv"),
        ] {
            assert_eq!(
                lookup(contract, ImportKey::Name(symbol)),
                None,
                "{contract}!{symbol} must keep the unknown-import trap"
            );
        }
    }

    #[test]
    fn crt_file_rows_bind_the_hle_entry_points() {
        // The seven slice-F file rows: five CRT contracts plus both `msvcp140` `_Fiopen` overloads.
        let rows = [
            (
                "api-ms-win-crt-stdio-l1-1-0",
                "fopen",
                crate::crt::fopen as *const (),
            ),
            (
                "api-ms-win-crt-stdio-l1-1-0",
                "_wfopen",
                crate::crt::_wfopen as *const (),
            ),
            (
                "api-ms-win-crt-stdio-l1-1-0",
                "fclose",
                crate::crt::fclose as *const (),
            ),
            (
                "api-ms-win-crt-filesystem-l1-1-0",
                "remove",
                crate::crt::remove as *const (),
            ),
            (
                "api-ms-win-crt-filesystem-l1-1-0",
                "_wstat64",
                crate::crt::_wstat64 as *const (),
            ),
            (
                "msvcp140",
                "?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z",
                crate::crt::fiopen_narrow as *const (),
            ),
            (
                "msvcp140",
                "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z",
                crate::crt::fiopen_wide as *const (),
            ),
        ];
        for (dll, symbol, address) in rows {
            for variant in [
                dll.to_owned(),
                format!("{dll}.dll"),
                dll.to_ascii_uppercase(),
                format!("{}.DLL", dll.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::Hle, "{variant}!{symbol}");
                assert_eq!(source.rule, Rule::Hle(address), "{variant}!{symbol}");
            }
        }

        // The neighbouring write stays a forward: the stream's data path is UCRT's, not HLE's.
        let fwrite = lookup("api-ms-win-crt-stdio-l1-1-0", ImportKey::Name("fwrite"))
            .unwrap_or_else(|| panic!("api-ms-win-crt-stdio-l1-1-0!fwrite resolves"));
        assert_eq!(fwrite.kind, RuleKind::SystemDll);
        assert_eq!(
            fwrite.rule,
            Rule::RequiredSystemDll {
                dll: "ucrtbase.dll",
                symbol: "fwrite",
            }
        );
    }
}
