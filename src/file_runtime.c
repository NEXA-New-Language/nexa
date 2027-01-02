/* NEXA file runtime: save_text / load_text / split and the other
 * language-level builtins (CLI args/exit/eprint, datetime, JSON,
 * HTTP, foundation).
 *
 * Linked into every generated program (UI or not), because these are
 * language-level builtins. Paths are used exactly as the program gives
 * them (relative paths resolve against the process working directory);
 * there is no sandbox. NEXA strings/arrays carry a 24-byte header
 * (len, cap, refcount) before the data; a value points at the data.
 * Returned strings/arrays are fresh heap values with refcount 1: the
 * caller owns them. Arguments are borrowed.
 */

#if defined(__linux__)
#define _GNU_SOURCE
#include <pthread.h>
#endif
#if defined(__APPLE__)
#include <pthread.h>
#endif
#ifdef _WIN32
#include <windows.h>
#endif
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>

/* Stack-overflow guard for deep recursion. `main` calls
 * __nexa_init_stack_limit once at startup; every action prologue
 * then compares the stack pointer (minus its frame) against
 * __nexa_stack_limit and reports "stack overflow" instead of
 * segfaulting when recursion runs out of stack. The limit leaves a
 * margin below for the error path itself (write + exit) and for
 * libc calls made from the deepest frame. Zero means "unknown":
 * the prologue comparison is unsigned, so a zero limit never
 * triggers and behavior falls back to the pre-guard status quo. */
uintptr_t __nexa_stack_limit = 0;

/* Command-line arguments, handed over by `main` at startup (the
 * generated main calls __nexa_init_args with its own argc/argv before
 * anything else). args() reads them from here. */
static int nexa_argc = 0;
static char **nexa_argv = NULL;

void __nexa_init_args(int argc, char **argv) {
    nexa_argc = argc;
    nexa_argv = argv;
}

void __nexa_init_stack_limit(void) {
    const uintptr_t margin = 128 * 1024;
    uintptr_t low = 0;
#if defined(_WIN32)
    ULONG_PTR stack_low = 0, stack_high = 0;
    GetCurrentThreadStackLimits(&stack_low, &stack_high);
    low = (uintptr_t)stack_low;
#elif defined(__APPLE__)
    void *top = pthread_get_stackaddr_np(pthread_self());
    size_t size = pthread_get_stacksize_np(pthread_self());
    if (top && size > 0) {
        low = (uintptr_t)top - (uintptr_t)size;
    }
#elif defined(__linux__)
    pthread_attr_t attr;
    if (pthread_getattr_np(pthread_self(), &attr) == 0) {
        void *addr = NULL;
        size_t size = 0;
        if (pthread_attr_getstack(&attr, &addr, &size) == 0 && addr && size > 0) {
            low = (uintptr_t)addr;
        }
        pthread_attr_destroy(&attr);
    }
#endif
    if (low != 0) {
        __nexa_stack_limit = low + margin;
    }
}

static void *nexa_alloc_block(size_t data_size) {
    char *block = malloc(24 + data_size);
    if (!block) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    return block;
}

static char *nexa_make_string(const char *data, size_t len) {
    char *block = nexa_alloc_block(len + 1);
    *(int64_t *)block = (int64_t)len;
    *(int64_t *)(block + 8) = (int64_t)len;
    *(int64_t *)(block + 16) = 1;
    memcpy(block + 24, data, len);
    block[24 + len] = '\0';
    return block + 24;
}

/* save_text(path, text): overwrite `path` with `text`. A path that
 * cannot be opened is a runtime error (the program asked to persist
 * data and silently losing it would be worse). `loc` is the call site's
 * "file:line:col: " prefix, like every other runtime error. */
void __nexa_save_text(const char *path, const char *text, const char *loc) {
    FILE *f = fopen(path, "wb");
    if (!f) {
        fprintf(stderr, "%sruntime error: cannot save file '%s'\n", loc, path);
        exit(1);
    }
    size_t len = strlen(text);
    if (len > 0 && fwrite(text, 1, len, f) != len) {
        fprintf(stderr, "%sruntime error: cannot save file '%s'\n", loc, path);
        fclose(f);
        exit(1);
    }
    fclose(f);
}

/* load_text(path) -> String: the file's contents, or "" when the file
 * does not exist (the first-launch case). Embedded NUL bytes truncate
 * the result, as with every NEXA string. */
char *__nexa_load_text(const char *path) {
    FILE *f = fopen(path, "rb");
    if (!f) {
        return nexa_make_string("", 0);
    }
    size_t cap = 4096;
    size_t len = 0;
    char *buf = malloc(cap);
    if (!buf) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    for (;;) {
        if (len == cap) {
            cap *= 2;
            buf = realloc(buf, cap);
            if (!buf) {
                fprintf(stderr, "out of memory\n");
                exit(1);
            }
        }
        size_t n = fread(buf + len, 1, cap - len, f);
        len += n;
        if (n == 0) {
            break;
        }
    }
    fclose(f);
    char *result = nexa_make_string(buf, len);
    free(buf);
    return result;
}

/* split(text, sep) -> [String]: split on every occurrence of `sep`.
 * split("", sep) is [] (so split(load_text(path), "\n") is empty on
 * first launch); an empty separator returns [text]. A trailing
 * separator yields a final empty piece, like most languages. */
char **__nexa_split(const char *text, const char *sep) {
    size_t text_len = strlen(text);
    size_t sep_len = strlen(sep);
    if (text_len == 0) {
        char *block = nexa_alloc_block(0);
        *(int64_t *)block = 0;
        *(int64_t *)(block + 8) = 0;
        *(int64_t *)(block + 16) = 1;
        return (char **)(block + 24);
    }
    size_t count = 1;
    if (sep_len > 0) {
        const char *p = text;
        while ((p = strstr(p, sep)) != NULL) {
            count++;
            p += sep_len;
        }
    }
    char *block = nexa_alloc_block(count * sizeof(char *));
    *(int64_t *)block = (int64_t)count;
    *(int64_t *)(block + 8) = (int64_t)count;
    *(int64_t *)(block + 16) = 1;
    char **items = (char **)(block + 24);
    if (sep_len == 0) {
        items[0] = nexa_make_string(text, text_len);
        return items;
    }
    size_t i = 0;
    const char *start = text;
    const char *p;
    while ((p = strstr(start, sep)) != NULL) {
        items[i++] = nexa_make_string(start, (size_t)(p - start));
        start = p + sep_len;
    }
    items[i] = nexa_make_string(start, strlen(start));
    return items;
}

/* args() -> [String]: the command-line arguments after the program
 * name ([] when there are none). A fresh owned array of fresh owned
 * strings on every call, like split. On Windows the arguments arrive
 * in the process ANSI code page (the CRT's argv), so non-ANSI
 * characters may not survive; that matches the rest of the runtime's
 * path handling. */
char **__nexa_args(void) {
    int64_t count = nexa_argc > 1 ? (int64_t)(nexa_argc - 1) : 0;
    char *block = nexa_alloc_block((size_t)count * sizeof(char *));
    *(int64_t *)block = count;
    *(int64_t *)(block + 8) = count;
    *(int64_t *)(block + 16) = 1;
    char **items = (char **)(block + 24);
    for (int64_t i = 0; i < count; i++) {
        const char *arg = nexa_argv[i + 1];
        items[i] = nexa_make_string(arg, strlen(arg));
    }
    return items;
}

/* exit(code): end the program with `code` as its exit status. The C
 * exit() flushes stdout/stderr first, so earlier print output is not
 * lost. The code is handed to the OS as-is (POSIX keeps the low 8
 * bits); no clamping, so exit(0) / exit(1) / exit(2) behave exactly
 * as a CLI user expects. Never returns. */
void __nexa_exit(int64_t code) {
    exit((int)code);
}

/* ------------------------------------------------------------------ */
/* foundation builtins: substring / char_at / to_string / parse_int /  */
/* parse_float                                                         */
/*                                                                     */
/* Strings are byte strings (len(s) counts bytes, NUL-terminated), so  */
/* substring/char_at index bytes: a multibyte UTF-8 character is       */
/* several positions and a slice can split it. Both clamp instead of   */
/* trapping -- out of range reads as "", a length past the end is      */
/* truncated, negative indices do not count from the end -- the same   */
/* "absence is a value" rule as load_text/json_get_*.                  */
/*                                                                     */
/* to_string renders Int/Float/Bool exactly as print does. The Float   */
/* variant takes the double's bits in an int64 (the code generators    */
/* pass every builtin argument in an integer register), mirroring      */
/* json_get_float returning its bits the same way.                     */
/*                                                                     */
/* parse_int/parse_float accept surrounding whitespace and a sign and  */
/* require the whole remaining text to be one number; anything else    */
/* (empty, trailing garbage, "inf"/"nan") reads as 0 / 0.0. There is   */
/* no Option yet to report failure with. An Int overflow clamps to     */
/* the Int range; a Float overflow is inf, underflow is 0.0.           */
/* ------------------------------------------------------------------ */

char *__nexa_substring(const char *s, int64_t start, int64_t length) {
    int64_t len = (int64_t)strlen(s);
    if (start < 0) start = 0;
    if (start > len) start = len;
    if (length < 0) length = 0;
    if (length > len - start) length = len - start;
    return nexa_make_string(s + start, (size_t)length);
}

/* char_at(s, i) -> String: the single byte at i as a 1-byte string,
 * or "" when i is out of range. There is no Char type. */
char *__nexa_char_at(const char *s, int64_t index) {
    int64_t len = (int64_t)strlen(s);
    if (index < 0 || index >= len) {
        return nexa_make_string("", 0);
    }
    return nexa_make_string(s + index, 1);
}

char *__nexa_to_string_int(int64_t value) {
    char buf[32];
    int n = snprintf(buf, sizeof(buf), "%lld", (long long)value);
    if (n < 0) return nexa_make_string("", 0);
    if ((size_t)n >= sizeof(buf)) n = (int)sizeof(buf) - 1;
    return nexa_make_string(buf, (size_t)n);
}

char *__nexa_to_string_bool(int64_t value) {
    return value ? nexa_make_string("true", 4) : nexa_make_string("false", 5);
}

char *__nexa_to_string_float(int64_t bits) {
    double value;
    memcpy(&value, &bits, sizeof(value));
    /* Same formatting as __nexa_format_float in the code generators
     * (which print uses): %.17g, then ".0" when the text has no '.',
     * exponent or nan/inf marker, so 4.0 reads as "4.0" not "4". */
    char buf[40];
    int n = snprintf(buf, sizeof(buf), "%.17g", value);
    if (n < 0) return nexa_make_string("", 0);
    if (n > 37) n = 37;
    int has_marker = 0;
    for (int i = 0; i < n; i++) {
        char c = buf[i];
        if (c == '.' || c == 'e' || c == 'E' || c == 'n' || c == 'i') {
            has_marker = 1;
            break;
        }
    }
    if (!has_marker) {
        buf[n] = '.';
        buf[n + 1] = '0';
        n += 2;
    }
    return nexa_make_string(buf, (size_t)n);
}

/* eprint(value): print's stderr twin, for Int/Float/String/Bool.
 * The scalar renderings go through the to_string helpers so eprint
 * formats exactly like print (Float keeps its ".0"); the temporary
 * string's block starts 24 bytes before the data. */
void __nexa_eprint_string(const char *value) {
    fprintf(stderr, "%s\n", value);
}

void __nexa_eprint_int(int64_t value) {
    char *text = __nexa_to_string_int(value);
    fprintf(stderr, "%s\n", text);
    free(text - 24);
}

void __nexa_eprint_bool(int64_t value) {
    char *text = __nexa_to_string_bool(value);
    fprintf(stderr, "%s\n", text);
    free(text - 24);
}

void __nexa_eprint_float(int64_t bits) {
    char *text = __nexa_to_string_float(bits);
    fprintf(stderr, "%s\n", text);
    free(text - 24);
}

static int nexa_is_space(char c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\v' ||
           c == '\f';
}

int64_t __nexa_parse_int(const char *s) {
    const char *p = s;
    while (nexa_is_space(*p)) p++;
    int negative = 0;
    if (*p == '+' || *p == '-') {
        negative = (*p == '-');
        p++;
    }
    if (*p < '0' || *p > '9') return 0;
    uint64_t limit = negative ? (uint64_t)INT64_MAX + 1 : (uint64_t)INT64_MAX;
    uint64_t acc = 0;
    int overflow = 0;
    while (*p >= '0' && *p <= '9') {
        uint64_t digit = (uint64_t)(*p - '0');
        if (!overflow) {
            if (acc > (limit - digit) / 10) {
                overflow = 1;
            } else {
                acc = acc * 10 + digit;
            }
        }
        p++;
    }
    while (nexa_is_space(*p)) p++;
    if (*p != '\0') return 0;
    if (overflow) return negative ? INT64_MIN : INT64_MAX;
    if (negative) {
        if (acc == (uint64_t)INT64_MAX + 1) return INT64_MIN;
        return -(int64_t)acc;
    }
    return (int64_t)acc;
}

/* Returns the double's bits in an int64, like __nexa_json_get_float. */
int64_t __nexa_parse_float(const char *s) {
    const char *p = s;
    while (nexa_is_space(*p)) p++;
    const char *start = p;
    if (*p == '+' || *p == '-') p++;
    int digits = 0;
    while (*p >= '0' && *p <= '9') {
        p++;
        digits++;
    }
    if (*p == '.') {
        p++;
        while (*p >= '0' && *p <= '9') {
            p++;
            digits++;
        }
    }
    if (digits == 0) return 0;
    if (*p == 'e' || *p == 'E') {
        p++;
        if (*p == '+' || *p == '-') p++;
        int exp_digits = 0;
        while (*p >= '0' && *p <= '9') {
            p++;
            exp_digits++;
        }
        if (exp_digits == 0) return 0;
    }
    const char *end = p;
    while (nexa_is_space(*p)) p++;
    if (*p != '\0') return 0;
    /* The text is one validated decimal number; strtod converts it.
     * (No setlocale call ever happens, so the decimal point is '.'
     * in the C locale.) Overflow yields inf, underflow 0.0. */
    char *conv_end = NULL;
    double value = strtod(start, &conv_end);
    if (conv_end != end) return 0;
    int64_t bits;
    memcpy(&bits, &value, sizeof(bits));
    return bits;
}

/* ------------------------------------------------------------------ */
/* datetime builtins: now / today / format_datetime                    */
/*                                                                     */
/* now() is Unix seconds (UTC epoch). today() and format_datetime(ts)  */
/* render in the machine's LOCAL timezone: "YYYY-MM-DD" and            */
/* "YYYY-MM-DD HH:MM:SS". An out-of-range timestamp renders as "".     */
/* ------------------------------------------------------------------ */

#include <time.h>

int64_t __nexa_now(void) {
    return (int64_t)time(NULL);
}

static int nexa_local_time(int64_t ts, struct tm *out) {
    time_t t = (time_t)ts;
#ifdef _WIN32
    return localtime_s(out, &t) == 0;
#else
    return localtime_r(&t, out) != NULL;
#endif
}

char *__nexa_today(void) {
    struct tm tmv;
    char buf[16];
    if (!nexa_local_time(__nexa_now(), &tmv)) {
        return nexa_make_string("", 0);
    }
    int n = snprintf(buf, sizeof(buf), "%04d-%02d-%02d",
                     tmv.tm_year + 1900, tmv.tm_mon + 1, tmv.tm_mday);
    if (n < 0 || (size_t)n >= sizeof(buf)) return nexa_make_string("", 0);
    return nexa_make_string(buf, (size_t)n);
}

char *__nexa_format_datetime(int64_t ts) {
    struct tm tmv;
    char buf[32];
    if (!nexa_local_time(ts, &tmv)) {
        return nexa_make_string("", 0);
    }
    int n = snprintf(buf, sizeof(buf), "%04d-%02d-%02d %02d:%02d:%02d",
                     tmv.tm_year + 1900, tmv.tm_mon + 1, tmv.tm_mday,
                     tmv.tm_hour, tmv.tm_min, tmv.tm_sec);
    if (n < 0 || (size_t)n >= sizeof(buf)) return nexa_make_string("", 0);
    return nexa_make_string(buf, (size_t)n);
}

/* ------------------------------------------------------------------ */
/* JSON builtins (no map type yet, so extraction from a string):       */
/*   json_escape(s)            -> escaped string contents (no quotes)  */
/*   json_has(json, key)       -> Bool                                 */
/*   json_get_string(json, key)-> String, "" when missing/wrong type   */
/*   json_get_int(json, key)   -> Int, 0 when missing/wrong type       */
/*   json_get_float(json, key) -> Float bits in int64 (codegen moves   */
/*                                them to the float return register),  */
/*                                0.0 when missing/wrong type          */
/*   json_get_bool(json, key)  -> Bool, false when missing/wrong type  */
/*                                                                     */
/* Only the TOP-LEVEL object's keys are searched; nested objects and   */
/* arrays are skipped correctly (strings included) but not searched.  */
/* Duplicate keys: the first wins. Malformed JSON behaves like a       */
/* missing key. This mirrors load_text returning "" for a missing      */
/* file: absence is a value, not a crash. Use json_has to tell a       */
/* missing key apart from an empty/zero/false value.                   */
/* ------------------------------------------------------------------ */

char *__nexa_json_escape(const char *s) {
    size_t cap = strlen(s) * 2 + 16;
    size_t len = 0;
    char *buf = malloc(cap);
    if (!buf) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    for (const unsigned char *p = (const unsigned char *)s; *p; p++) {
        char tmp[8];
        const char *piece = tmp;
        size_t plen;
        switch (*p) {
            case '"': piece = "\\\""; plen = 2; break;
            case '\\': piece = "\\\\"; plen = 2; break;
            case '\n': piece = "\\n"; plen = 2; break;
            case '\r': piece = "\\r"; plen = 2; break;
            case '\t': piece = "\\t"; plen = 2; break;
            case '\b': piece = "\\b"; plen = 2; break;
            case '\f': piece = "\\f"; plen = 2; break;
            default:
                if (*p < 0x20) {
                    plen = (size_t)snprintf(tmp, sizeof(tmp), "\\u%04x", *p);
                } else {
                    tmp[0] = (char)*p;
                    plen = 1;
                }
                break;
        }
        if (len + plen > cap) {
            cap = (len + plen) * 2;
            buf = realloc(buf, cap);
            if (!buf) {
                fprintf(stderr, "out of memory\n");
                exit(1);
            }
        }
        memcpy(buf + len, piece, plen);
        len += plen;
    }
    char *result = nexa_make_string(buf, len);
    free(buf);
    return result;
}

static const char *json_skip_ws(const char *p) {
    while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
    return p;
}

static int json_hex4(const char *p, unsigned *out) {
    unsigned v = 0;
    for (int i = 0; i < 4; i++) {
        char c = p[i];
        v <<= 4;
        if (c >= '0' && c <= '9') v |= (unsigned)(c - '0');
        else if (c >= 'a' && c <= 'f') v |= (unsigned)(c - 'a' + 10);
        else if (c >= 'A' && c <= 'F') v |= (unsigned)(c - 'A' + 10);
        else return 0;
    }
    *out = v;
    return 1;
}

/* Append one Unicode code point as UTF-8. Returns bytes written. */
static size_t json_put_utf8(char *buf, unsigned cp) {
    if (cp < 0x80) {
        buf[0] = (char)cp;
        return 1;
    }
    if (cp < 0x800) {
        buf[0] = (char)(0xC0 | (cp >> 6));
        buf[1] = (char)(0x80 | (cp & 0x3F));
        return 2;
    }
    if (cp < 0x10000) {
        buf[0] = (char)(0xE0 | (cp >> 12));
        buf[1] = (char)(0x80 | ((cp >> 6) & 0x3F));
        buf[2] = (char)(0x80 | (cp & 0x3F));
        return 3;
    }
    buf[0] = (char)(0xF0 | (cp >> 18));
    buf[1] = (char)(0x80 | ((cp >> 12) & 0x3F));
    buf[2] = (char)(0x80 | ((cp >> 6) & 0x3F));
    buf[3] = (char)(0x80 | (cp & 0x3F));
    return 4;
}

/* Parse a JSON string at `p` (must point at the opening quote).
 * On success returns a malloc'd decoded string and sets *end past the
 * closing quote. On malformed input returns NULL. */
static char *json_parse_string(const char *p, const char **end) {
    if (*p != '"') return NULL;
    p++;
    size_t cap = 32, len = 0;
    char *buf = malloc(cap);
    if (!buf) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    for (;;) {
        unsigned char c = (unsigned char)*p;
        if (c == '\0' || c < 0x20) {
            free(buf);
            return NULL;
        }
        if (c == '"') {
            p++;
            break;
        }
        char tmp[4];
        size_t tlen;
        if (c == '\\') {
            p++;
            switch (*p) {
                case '"': tmp[0] = '"'; tlen = 1; p++; break;
                case '\\': tmp[0] = '\\'; tlen = 1; p++; break;
                case '/': tmp[0] = '/'; tlen = 1; p++; break;
                case 'b': tmp[0] = '\b'; tlen = 1; p++; break;
                case 'f': tmp[0] = '\f'; tlen = 1; p++; break;
                case 'n': tmp[0] = '\n'; tlen = 1; p++; break;
                case 'r': tmp[0] = '\r'; tlen = 1; p++; break;
                case 't': tmp[0] = '\t'; tlen = 1; p++; break;
                case 'u': {
                    unsigned cp;
                    if (!json_hex4(p + 1, &cp)) {
                        free(buf);
                        return NULL;
                    }
                    p += 5;
                    if (cp >= 0xD800 && cp <= 0xDBFF && p[0] == '\\' && p[1] == 'u') {
                        unsigned lo;
                        if (json_hex4(p + 2, &lo) && lo >= 0xDC00 && lo <= 0xDFFF) {
                            cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            p += 6;
                        }
                    }
                    if (cp >= 0xD800 && cp <= 0xDFFF) cp = 0xFFFD;
                    tlen = json_put_utf8(tmp, cp);
                    break;
                }
                default:
                    free(buf);
                    return NULL;
            }
        } else {
            tmp[0] = (char)c;
            tlen = 1;
            p++;
        }
        if (len + tlen + 1 > cap) {
            cap = (len + tlen + 1) * 2;
            buf = realloc(buf, cap);
            if (!buf) {
                fprintf(stderr, "out of memory\n");
                exit(1);
            }
        }
        memcpy(buf + len, tmp, tlen);
        len += tlen;
    }
    buf[len] = '\0';
    *end = p;
    return buf;
}

/* Skip one JSON value at `p`. Returns past the value, or NULL if
 * malformed. Depth is capped so hostile nesting cannot overflow. */
static const char *json_skip_value(const char *p, int depth) {
    if (depth > 64) return NULL;
    p = json_skip_ws(p);
    if (*p == '"') {
        const char *end;
        char *s = json_parse_string(p, &end);
        if (!s) return NULL;
        free(s);
        return end;
    }
    if (*p == '{' || *p == '[') {
        char close = (*p == '{') ? '}' : ']';
        p = json_skip_ws(p + 1);
        if (*p == close) return p + 1;
        for (;;) {
            if (close == '}') {
                const char *end;
                char *k = json_parse_string(json_skip_ws(p), &end);
                if (!k) return NULL;
                free(k);
                p = json_skip_ws(end);
                if (*p != ':') return NULL;
                p++;
            }
            p = json_skip_value(p, depth + 1);
            if (!p) return NULL;
            p = json_skip_ws(p);
            if (*p == ',') {
                p++;
                continue;
            }
            if (*p == close) return p + 1;
            return NULL;
        }
    }
    if (strncmp(p, "true", 4) == 0) return p + 4;
    if (strncmp(p, "false", 5) == 0) return p + 5;
    if (strncmp(p, "null", 4) == 0) return p + 4;
    /* Number: -?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)? */
    const char *q = p;
    if (*q == '-') q++;
    if (*q == '0') {
        q++;
    } else if (*q >= '1' && *q <= '9') {
        while (*q >= '0' && *q <= '9') q++;
    } else {
        return NULL;
    }
    if (*q == '.') {
        q++;
        if (!(*q >= '0' && *q <= '9')) return NULL;
        while (*q >= '0' && *q <= '9') q++;
    }
    if (*q == 'e' || *q == 'E') {
        q++;
        if (*q == '+' || *q == '-') q++;
        if (!(*q >= '0' && *q <= '9')) return NULL;
        while (*q >= '0' && *q <= '9') q++;
    }
    return q;
}

/* Find `key` in the top-level object. Returns a pointer to the value,
 * or NULL when absent/malformed. */
static const char *json_find(const char *json, const char *key) {
    const char *p = json_skip_ws(json);
    if (*p != '{') return NULL;
    p = json_skip_ws(p + 1);
    if (*p == '}') return NULL;
    for (;;) {
        const char *end;
        char *k = json_parse_string(p, &end);
        if (!k) return NULL;
        int match = strcmp(k, key) == 0;
        free(k);
        p = json_skip_ws(end);
        if (*p != ':') return NULL;
        p = json_skip_ws(p + 1);
        if (match) return p;
        p = json_skip_value(p, 0);
        if (!p) return NULL;
        p = json_skip_ws(p);
        if (*p == ',') {
            p = json_skip_ws(p + 1);
            continue;
        }
        return NULL;
    }
}

int64_t __nexa_json_has(const char *json, const char *key) {
    const char *v = json_find(json, key);
    if (!v) return 0;
    /* A malformed value counts as absent. */
    return json_skip_value(v, 0) != NULL;
}

char *__nexa_json_get_string(const char *json, const char *key) {
    const char *v = json_find(json, key);
    if (!v || *v != '"') return nexa_make_string("", 0);
    const char *end;
    char *s = json_parse_string(v, &end);
    if (!s) return nexa_make_string("", 0);
    char *result = nexa_make_string(s, strlen(s));
    free(s);
    return result;
}

int64_t __nexa_json_get_int(const char *json, const char *key) {
    const char *v = json_find(json, key);
    if (!v) return 0;
    const char *end = json_skip_value(v, 0);
    if (!end) return 0;
    /* Integers only: a fraction/exponent is a Float, not an Int. */
    for (const char *p = v; p < end; p++) {
        if (*p == '.' || *p == 'e' || *p == 'E') return 0;
    }
    return (int64_t)strtoll(v, NULL, 10);
}

int64_t __nexa_json_get_float(const char *json, const char *key) {
    const char *v = json_find(json, key);
    double d = 0.0;
    if (v && json_skip_value(v, 0) &&
        (*v == '-' || (*v >= '0' && *v <= '9'))) {
        d = strtod(v, NULL);
    }
    int64_t bits;
    memcpy(&bits, &d, sizeof(bits));
    return bits;
}

int64_t __nexa_json_get_bool(const char *json, const char *key) {
    const char *v = json_find(json, key);
    if (!v) return 0;
    if (strncmp(v, "true", 4) == 0 && json_skip_value(v, 0)) return 1;
    return 0;
}

/* ------------------------------------------------------------------ */
/* HTTP builtins: http_get / http_post / http_status, plus the        */
/* header variants http_get_headers(url, headers) and                 */
/* http_post_headers(url, body, headers), where headers is a          */
/* [String] of "Name: value" lines (e.g. an Authorization bearer      */
/* token). An empty header array behaves exactly like the plain       */
/* variant.                                                            */
/*                                                                     */
/*   http_get(url)        -> String, response body                     */
/*   http_post(url, body) -> String, response body                     */
/*                             (Content-Type: application/json,        */
/*                              body sent exactly as given)            */
/*   http_status()        -> Int, status of the last request,          */
/*                             0 when it never completed               */
/*                                                                     */
/* Headers are validated before any request is made: the name must    */
/* be an RFC token, the value must not contain CR/LF or other         */
/* control characters, framing/hop-by-hop headers (Content-Length,   */
/* Transfer-Encoding, Connection, ...) are refused, and count /       */
/* name / value / total sizes are capped. An invalid header fails     */
/* the whole request as "" with http_status() == 0; nothing is sent.  */
/* A user-supplied Content-Type replaces the http_post default (two   */
/* Content-Type headers are refused as ambiguous). An empty value     */
/* ("Name:") sends an empty header. Header values never travel in     */
/* curl's argv, where other processes of the same user could read     */
/* them from the process list: on POSIX they are fed to curl as a     */
/* config file over an inherited pipe fd, on Windows through a       */
/* delete-on-close temporary config file. On redirects curl strips    */
/* Authorization when the host changes (kept on same-host redirects); */
/* other custom headers (e.g. X-Api-Key) are forwarded by curl even   */
/* cross-host, so prefer Authorization for secrets.                   */
/*                                                                     */
/* Transport is the system `curl` executable, spawned directly with    */
/* an argv array (never through a shell, so URL/body cannot inject     */
/* commands; the POST body travels over stdin, not argv). Why curl:    */
/* TLS needs a maintained stack and CA store, linking libcurl would    */
/* add a link dependency to every generated program on all five        */
/* targets (and break the zig/MinGW cross links), and a hand-rolled    */
/* socket client cannot do https at all. curl ships by default on      */
/* Linux, macOS and Windows 10+. If curl is missing, requests fail     */
/* as "" with http_status() == 0. Certificate verification is curl's   */
/* default and is never disabled; `-q` is passed first so a user       */
/* ~/.curlrc cannot weaken these settings.                             */
/*                                                                     */
/* Failure model mirrors load_text ("absence is a value"): a           */
/* transport failure (bad URL, DNS, connect, TLS, timeout, oversize)   */
/* returns "" and sets http_status() to 0. An HTTP error status is     */
/* NOT a transport failure: the body is returned as-is (APIs put       */
/* error detail there) and http_status() reports e.g. 404, so check    */
/* http_status() to tell success from failure.                         */
/*                                                                     */
/* Limits: http/https URLs only (no userinfo credentials in the URL),  */
/* redirects followed up to 5 (http/https only; a POST redirected      */
/* with 301/302/303 becomes a GET, per curl/HTTP convention), 10s      */
/* connect timeout, 30s total, response body capped at 10 MiB.         */
/* Proxy environment variables are honored by curl as usual.           */
/* ------------------------------------------------------------------ */

#define NEXA_HTTP_MAX_BODY (10 * 1024 * 1024)
#define NEXA_HTTP_MARKER "\n__NEXA_HTTP_STATUS__:"

static int64_t nexa_http_last_status = 0;

int64_t __nexa_http_status(void) {
    return nexa_http_last_status;
}

static int nexa_http_url_ok(const char *url) {
    const char *authority;
    if (strncmp(url, "http://", 7) == 0) {
        authority = url + 7;
    } else if (strncmp(url, "https://", 8) == 0) {
        authority = url + 8;
    } else {
        return 0;
    }
    if (*authority == '\0' || *authority == '/' || *authority == '?' ||
        *authority == '#') {
        return 0;
    }
    int in_authority = 1;
    for (const unsigned char *p = (const unsigned char *)url; *p; p++) {
        /* No whitespace/control (request splitting, Windows command
         * line quoting), no quote/backslash/backtick. argv passing
         * already prevents shell injection; this is belt and braces
         * and keeps the Windows command line trivially quotable. */
        if (*p <= 0x20 || *p == 0x7f || *p == '"' || *p == '\\' ||
            *p == '`') {
            return 0;
        }
        if (in_authority && p >= (const unsigned char *)authority) {
            if (*p == '/' || *p == '?' || *p == '#') {
                in_authority = 0;
            } else if (*p == '@') {
                /* No credentials embedded in the URL. */
                return 0;
            }
        }
    }
    return 1;
}

#define NEXA_HTTP_MAX_HEADERS 64
#define NEXA_HTTP_MAX_HEADER_NAME 128
#define NEXA_HTTP_MAX_HEADER_VALUE 8192
#define NEXA_HTTP_MAX_HEADERS_TOTAL 32768

static int nexa_http_header_name_char(unsigned char c) {
    if ((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
        (c >= '0' && c <= '9')) {
        return 1;
    }
    switch (c) {
    case '!': case '#': case '$': case '%': case '&': case '\'':
    case '*': case '+': case '-': case '.': case '^': case '_':
    case '`': case '|': case '~':
        return 1;
    default:
        return 0;
    }
}

static int nexa_http_name_is(const char *name, size_t len,
                             const char *word) {
    size_t i;
    if (strlen(word) != len) return 0;
    for (i = 0; i < len; i++) {
        char a = name[i], b = word[i];
        if (a >= 'A' && a <= 'Z') a = (char)(a - 'A' + 'a');
        if (a != b) return 0;
    }
    return 1;
}

/* Append a fixed literal to the curl config buffer. Returns 0 when
 * snprintf reports an error or would truncate (its return value is
 * the would-be length, so adding it unchecked could push `used`
 * past the buffer -- CodeQL cpp/overflowing-snprintf). */
static int nexa_http_config_append(char *config, size_t cap,
                                   size_t *used, const char *text) {
    if (*used >= cap) return 0;
    int n = snprintf(config + *used, cap - *used, "%s", text);
    if (n < 0 || (size_t)n >= cap - *used) return 0;
    *used += (size_t)n;
    return 1;
}

/* Validate the [String] header array and render it as a curl config
 * fragment (one `header = "Name: value"` line per header, with the
 * value's quotes/backslashes escaped for the config parser). Returns
 * a malloc'd string ("" for an empty array), or NULL when any header
 * is invalid; *has_content_type reports a user Content-Type. The
 * array header (len, cap, refcount) sits 24 bytes before the data,
 * as with every NEXA array. */
static char *nexa_http_build_config(char **headers,
                                    int *has_content_type) {
    *has_content_type = 0;
    int64_t count = ((int64_t *)headers)[-3];
    if (count < 0 || count > NEXA_HTTP_MAX_HEADERS) return NULL;
    /* Worst case: every value byte escaped, plus per-line framing. */
    size_t cap = 2 * NEXA_HTTP_MAX_HEADERS_TOTAL +
                 NEXA_HTTP_MAX_HEADERS * 32 + 1;
    char *config = malloc(cap);
    if (!config) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    size_t used = 0;
    size_t total = 0;
    config[0] = '\0';
    for (int64_t h = 0; h < count; h++) {
        const char *line = headers[h];
        if (!line) goto invalid;
        const char *colon = strchr(line, ':');
        if (!colon) goto invalid;
        size_t name_len = (size_t)(colon - line);
        if (name_len == 0 || name_len > NEXA_HTTP_MAX_HEADER_NAME) {
            goto invalid;
        }
        for (size_t i = 0; i < name_len; i++) {
            if (!nexa_http_header_name_char((unsigned char)line[i])) {
                goto invalid;
            }
        }
        /* Framing and hop-by-hop headers are curl's business; a
         * user-supplied Content-Length could desync the body. */
        static const char *const refused[] = {
            "content-length", "transfer-encoding", "connection",
            "keep-alive", "te", "trailer", "upgrade", "proxy-connection",
        };
        for (size_t i = 0; i < sizeof(refused) / sizeof(refused[0]); i++) {
            if (nexa_http_name_is(line, name_len, refused[i])) {
                goto invalid;
            }
        }
        if (nexa_http_name_is(line, name_len, "content-type")) {
            if (*has_content_type) goto invalid; /* ambiguous */
            *has_content_type = 1;
        }
        const unsigned char *value = (const unsigned char *)colon + 1;
        while (*value == ' ' || *value == '\t') value++;
        size_t value_len = strlen((const char *)value);
        while (value_len > 0 &&
               (value[value_len - 1] == ' ' ||
                value[value_len - 1] == '\t')) {
            value_len--;
        }
        if (value_len > NEXA_HTTP_MAX_HEADER_VALUE) goto invalid;
        for (size_t i = 0; i < value_len; i++) {
            unsigned char c = value[i];
            /* No CR/LF or other controls (header injection); tab,
             * printable ASCII and obs-text (UTF-8) are fine. */
            if ((c < 0x20 && c != '\t') || c == 0x7f) goto invalid;
        }
        total += name_len + value_len;
        if (total > NEXA_HTTP_MAX_HEADERS_TOTAL) goto invalid;
        if (!nexa_http_config_append(config, cap, &used,
                                     "header = \"")) {
            goto invalid;
        }
        memcpy(config + used, line, name_len);
        used += name_len;
        if (value_len == 0) {
            /* curl sends an empty header for "Name;" ("Name:" would
             * remove it instead). */
            if (!nexa_http_config_append(config, cap, &used,
                                         ";\"\n")) {
                goto invalid;
            }
        } else {
            if (!nexa_http_config_append(config, cap, &used, ": ")) {
                goto invalid;
            }
            for (size_t i = 0; i < value_len; i++) {
                if (value[i] == '"' || value[i] == '\\') {
                    config[used++] = '\\';
                }
                config[used++] = (char)value[i];
            }
            if (!nexa_http_config_append(config, cap, &used,
                                         "\"\n")) {
                goto invalid;
            }
        }
    }
    config[used] = '\0';
    return config;
invalid:
    free(config);
    return NULL;
}

/* Parse curl's trailing write-out marker. On success sets *status and
 * *body_len (excluding the marker) and returns 1. */
static int nexa_http_parse_result(char *buf, size_t len, int64_t *status,
                                  size_t *body_len) {
    size_t marker_len = strlen(NEXA_HTTP_MARKER) + 3;
    if (len < marker_len) return 0;
    const char *tail = buf + len - marker_len;
    if (strncmp(tail, NEXA_HTTP_MARKER, strlen(NEXA_HTTP_MARKER)) != 0) {
        return 0;
    }
    const char *digits = tail + strlen(NEXA_HTTP_MARKER);
    for (int i = 0; i < 3; i++) {
        if (digits[i] < '0' || digits[i] > '9') return 0;
    }
    *status = (digits[0] - '0') * 100 + (digits[1] - '0') * 10 +
              (digits[2] - '0');
    *body_len = len - marker_len;
    return 1;
}

#ifndef _WIN32

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

/* Run curl, feeding `body` (NULL for GET) on stdin and capturing
 * stdout. When `config` is non-empty it carries the validated custom
 * headers as a curl config fragment, fed over an inherited pipe on
 * fd 3 (`-K /dev/fd/3`) so header values -- bearer tokens included --
 * never appear in curl's argv / the process list. Returns a malloc'd
 * buffer (body + status marker) or NULL on any transport failure;
 * *out_len receives its length. */
static char *nexa_http_run_curl(const char *url, const char *body,
                                const char *config, int has_content_type,
                                size_t *out_len) {
    int use_config = config && config[0] != '\0';
    int out_pipe[2];
    int in_pipe[2] = {-1, -1};
    int cfg_pipe[2] = {-1, -1};
    if (pipe(out_pipe) != 0) return NULL;
    if ((body && pipe(in_pipe) != 0) ||
        (use_config && pipe(cfg_pipe) != 0)) {
        close(out_pipe[0]);
        close(out_pipe[1]);
        if (in_pipe[0] >= 0) {
            close(in_pipe[0]);
            close(in_pipe[1]);
        }
        return NULL;
    }
    pid_t pid = fork();
    if (pid < 0) {
        close(out_pipe[0]);
        close(out_pipe[1]);
        if (body) {
            close(in_pipe[0]);
            close(in_pipe[1]);
        }
        if (use_config) {
            close(cfg_pipe[0]);
            close(cfg_pipe[1]);
        }
        return NULL;
    }
    if (pid == 0) {
        /* Child: stdout to the pipe, stderr to /dev/null, stdin from
         * the body pipe (or /dev/null for GET), config on fd 3. */
        int devnull = open("/dev/null", O_RDWR);
        dup2(out_pipe[1], STDOUT_FILENO);
        if (devnull >= 0) dup2(devnull, STDERR_FILENO);
        if (body) {
            dup2(in_pipe[0], STDIN_FILENO);
        } else if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
        }
        if (use_config && cfg_pipe[0] != 3) {
            dup2(cfg_pipe[0], 3);
        }
        int fds[7] = {out_pipe[0], out_pipe[1], in_pipe[0], in_pipe[1],
                      cfg_pipe[0], cfg_pipe[1], devnull};
        for (int i = 0; i < 7; i++) {
            if (fds[i] > STDERR_FILENO && !(use_config && fds[i] == 3)) {
                close(fds[i]);
            }
        }
        char *argv[32];
        int i = 0;
        argv[i++] = "curl";
        argv[i++] = "-q"; /* ignore ~/.curlrc */
        if (use_config) {
            argv[i++] = "-K";
            argv[i++] = "/dev/fd/3";
        }
        argv[i++] = "--silent";
        argv[i++] = "--proto";
        argv[i++] = "=http,https";
        argv[i++] = "--proto-redir";
        argv[i++] = "=http,https";
        argv[i++] = "--location";
        argv[i++] = "--max-redirs";
        argv[i++] = "5";
        argv[i++] = "--connect-timeout";
        argv[i++] = "10";
        argv[i++] = "--max-time";
        argv[i++] = "30";
        argv[i++] = "--max-filesize";
        argv[i++] = "10485760";
        argv[i++] = "--compressed";
        argv[i++] = "-A";
        argv[i++] = "NEXA";
        argv[i++] = "-w";
        argv[i++] = NEXA_HTTP_MARKER "%{http_code}";
        if (body) {
            if (!has_content_type) {
                argv[i++] = "-H";
                argv[i++] = "Content-Type: application/json";
            }
            argv[i++] = "--data-binary";
            argv[i++] = "@-";
        }
        argv[i++] = "--";
        argv[i++] = (char *)url;
        argv[i] = NULL;
        execvp("curl", argv);
        _exit(127);
    }
    /* Parent. Two writers (POST body, header config) and one reader,
     * all non-blocking under poll so none can deadlock the others. */
    close(out_pipe[1]);
    if (body) close(in_pipe[0]);
    if (use_config) close(cfg_pipe[0]);
    int out_fd = out_pipe[0];
    struct {
        int fd;
        const char *data;
        size_t len;
        size_t sent;
    } writers[2] = {
        {body ? in_pipe[1] : -1, body, body ? strlen(body) : 0, 0},
        {use_config ? cfg_pipe[1] : -1, config,
         use_config ? strlen(config) : 0, 0},
    };
    fcntl(out_fd, F_SETFL, O_NONBLOCK);
    for (int w = 0; w < 2; w++) {
        if (writers[w].fd >= 0) {
            fcntl(writers[w].fd, F_SETFL, O_NONBLOCK);
            if (writers[w].len == 0) {
                close(writers[w].fd);
                writers[w].fd = -1;
            }
        }
    }
    void (*old_sigpipe)(int) = signal(SIGPIPE, SIG_IGN);

    size_t cap = 65536, len = 0;
    char *buf = malloc(cap);
    if (!buf) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    int failed = 0;
    int reading = 1;
    while (reading || writers[0].fd >= 0 || writers[1].fd >= 0) {
        struct pollfd fds[3];
        fds[0].fd = reading ? out_fd : -1;
        fds[0].events = POLLIN;
        fds[0].revents = 0;
        for (int w = 0; w < 2; w++) {
            fds[w + 1].fd = writers[w].fd;
            fds[w + 1].events = POLLOUT;
            fds[w + 1].revents = 0;
        }
        int ready = poll(fds, 3, 35000);
        if (ready < 0) {
            if (errno == EINTR) continue;
            failed = 1;
            break;
        }
        if (ready == 0) { /* curl's own --max-time should fire first */
            failed = 1;
            break;
        }
        for (int w = 0; w < 2; w++) {
            if (writers[w].fd < 0) continue;
            if (fds[w + 1].revents & (POLLOUT | POLLERR | POLLHUP)) {
                ssize_t n = write(writers[w].fd,
                                  writers[w].data + writers[w].sent,
                                  writers[w].len - writers[w].sent);
                if (n > 0) {
                    writers[w].sent += (size_t)n;
                } else if (n < 0 && errno != EAGAIN && errno != EINTR) {
                    writers[w].sent = writers[w].len; /* curl stopped */
                }
                if (writers[w].sent >= writers[w].len) {
                    close(writers[w].fd);
                    writers[w].fd = -1;
                }
            }
        }
        if (fds[0].revents & (POLLIN | POLLERR | POLLHUP)) {
            if (len == cap) {
                cap *= 2;
                buf = realloc(buf, cap);
                if (!buf) {
                    fprintf(stderr, "out of memory\n");
                    exit(1);
                }
            }
            ssize_t n = read(out_fd, buf + len, cap - len);
            if (n > 0) {
                len += (size_t)n;
                if (len > NEXA_HTTP_MAX_BODY + 64) {
                    failed = 1; /* oversize: stop, discard */
                    break;
                }
            } else if (n == 0) {
                reading = 0;
            } else if (errno != EAGAIN && errno != EINTR) {
                failed = 1;
                break;
            }
        }
    }
    close(out_fd);
    for (int w = 0; w < 2; w++) {
        if (writers[w].fd >= 0) close(writers[w].fd);
    }
    if (failed) kill(pid, SIGKILL);
    int wstatus = 0;
    while (waitpid(pid, &wstatus, 0) < 0 && errno == EINTR) {
    }
    signal(SIGPIPE, old_sigpipe);
    if (failed || !WIFEXITED(wstatus) || WEXITSTATUS(wstatus) != 0) {
        free(buf);
        return NULL;
    }
    *out_len = len;
    return buf;
}

#else /* _WIN32 */

#define WIN32_LEAN_AND_MEAN
#include <windows.h>

struct nexa_http_writer {
    HANDLE pipe;
    const char *body;
    size_t len;
};

static DWORD WINAPI nexa_http_writer_thread(LPVOID arg) {
    struct nexa_http_writer *w = (struct nexa_http_writer *)arg;
    size_t sent = 0;
    while (sent < w->len) {
        DWORD chunk = (DWORD)((w->len - sent > 65536) ? 65536
                                                       : w->len - sent);
        DWORD written = 0;
        if (!WriteFile(w->pipe, w->body + sent, chunk, &written, NULL)) {
            break;
        }
        sent += written;
    }
    CloseHandle(w->pipe);
    return 0;
}

/* Windows twin of the POSIX runner. The URL is validated to contain
 * no quote/backslash/space, and every other argument is a fixed
 * literal, so the command line needs no further escaping; the POST
 * body still travels over stdin. Custom headers go through a
 * delete-on-close temporary config file in the user's temp directory
 * (kept open while curl runs, removed when the handle closes), never
 * through argv, so tokens stay out of the process command line. If
 * the temp file cannot be created the request fails closed instead
 * of falling back to argv. curl.exe ships with Windows 10+. */
static char *nexa_http_run_curl(const char *url, const char *body,
                                const char *config, int has_content_type,
                                size_t *out_len) {
    int use_config = config && config[0] != '\0';
    SECURITY_ATTRIBUTES sa;
    sa.nLength = sizeof(sa);
    sa.lpSecurityDescriptor = NULL;
    sa.bInheritHandle = TRUE;
    HANDLE out_read = NULL, out_write = NULL;
    HANDLE in_read = NULL, in_write = NULL;
    HANDLE cfg_handle = INVALID_HANDLE_VALUE;
    char cfg_path[MAX_PATH];
    cfg_path[0] = '\0';
    if (!CreatePipe(&out_read, &out_write, &sa, 0)) return NULL;
    SetHandleInformation(out_read, HANDLE_FLAG_INHERIT, 0);
    if (body) {
        if (!CreatePipe(&in_read, &in_write, &sa, 0)) {
            CloseHandle(out_read);
            CloseHandle(out_write);
            return NULL;
        }
        SetHandleInformation(in_write, HANDLE_FLAG_INHERIT, 0);
    }
    if (use_config) {
        char temp_dir[MAX_PATH];
        DWORD dir_len = GetTempPathA(MAX_PATH, temp_dir);
        if (dir_len == 0 || dir_len >= MAX_PATH ||
            GetTempFileNameA(temp_dir, "nex", 0, cfg_path) == 0) {
            CloseHandle(out_read);
            CloseHandle(out_write);
            if (body) {
                CloseHandle(in_read);
                CloseHandle(in_write);
            }
            return NULL;
        }
        cfg_handle = CreateFileA(
            cfg_path, GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE, NULL);
        int wrote = 0;
        if (cfg_handle != INVALID_HANDLE_VALUE) {
            size_t cfg_len = strlen(config);
            size_t sent = 0;
            wrote = 1;
            while (sent < cfg_len) {
                DWORD chunk = (DWORD)((cfg_len - sent > 65536)
                                          ? 65536
                                          : cfg_len - sent);
                DWORD written = 0;
                if (!WriteFile(cfg_handle, config + sent, chunk,
                               &written, NULL) ||
                    written == 0) {
                    wrote = 0;
                    break;
                }
                sent += written;
            }
            if (wrote) FlushFileBuffers(cfg_handle);
        }
        if (!wrote) {
            if (cfg_handle != INVALID_HANDLE_VALUE) {
                CloseHandle(cfg_handle);
            }
            DeleteFileA(cfg_path);
            CloseHandle(out_read);
            CloseHandle(out_write);
            if (body) {
                CloseHandle(in_read);
                CloseHandle(in_write);
            }
            return NULL;
        }
    }
    char cfg_arg[MAX_PATH + 16];
    cfg_arg[0] = '\0';
    if (use_config) {
        /* Windows file names cannot contain a quote, so quoting the
         * temp path (which may contain spaces) is sufficient. */
        int cn = snprintf(cfg_arg, sizeof(cfg_arg), "-K \"%s\" ",
                          cfg_path);
        if (cn < 0 || (size_t)cn >= sizeof(cfg_arg)) {
            CloseHandle(out_read);
            CloseHandle(out_write);
            if (body) {
                CloseHandle(in_read);
                CloseHandle(in_write);
            }
            if (cfg_handle != INVALID_HANDLE_VALUE) {
                CloseHandle(cfg_handle);
            }
            if (cfg_path[0]) DeleteFileA(cfg_path);
            return NULL;
        }
    }
    char cmdline[8192];
    int n = snprintf(
        cmdline, sizeof(cmdline),
        "curl.exe -q %s--silent --proto =http,https --proto-redir "
        "=http,https --location --max-redirs 5 --connect-timeout 10 "
        "--max-time 30 --max-filesize 10485760 --compressed -A NEXA "
        "-w \"\n__NEXA_HTTP_STATUS__:%%{http_code}\" %s -- \"%s\"",
        cfg_arg,
        body ? (has_content_type
                    ? "--data-binary @-"
                    : "-H \"Content-Type: application/json\" "
                      "--data-binary @-")
             : "",
        url);
    if (n < 0 || (size_t)n >= sizeof(cmdline)) {
        CloseHandle(out_read);
        CloseHandle(out_write);
        if (body) {
            CloseHandle(in_read);
            CloseHandle(in_write);
        }
        if (cfg_handle != INVALID_HANDLE_VALUE) CloseHandle(cfg_handle);
        if (cfg_path[0]) DeleteFileA(cfg_path);
        return NULL;
    }
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    memset(&si, 0, sizeof(si));
    memset(&pi, 0, sizeof(pi));
    si.cb = sizeof(si);
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdOutput = out_write;
    si.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    si.hStdInput = body ? in_read : GetStdHandle(STD_INPUT_HANDLE);
    if (!CreateProcessA(NULL, cmdline, NULL, NULL, TRUE,
                        CREATE_NO_WINDOW, NULL, NULL, &si, &pi)) {
        CloseHandle(out_read);
        CloseHandle(out_write);
        if (body) {
            CloseHandle(in_read);
            CloseHandle(in_write);
        }
        if (cfg_handle != INVALID_HANDLE_VALUE) CloseHandle(cfg_handle);
        if (cfg_path[0]) DeleteFileA(cfg_path);
        return NULL;
    }
    CloseHandle(out_write);
    if (body) CloseHandle(in_read);
    struct nexa_http_writer writer;
    HANDLE thread = NULL;
    if (body) {
        writer.pipe = in_write;
        writer.body = body;
        writer.len = strlen(body);
        thread = CreateThread(NULL, 0, nexa_http_writer_thread, &writer,
                              0, NULL);
        if (!thread) CloseHandle(in_write);
    }
    size_t cap = 65536, len = 0;
    char *buf = malloc(cap);
    if (!buf) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    int failed = 0;
    for (;;) {
        if (len == cap) {
            cap *= 2;
            buf = realloc(buf, cap);
            if (!buf) {
                fprintf(stderr, "out of memory\n");
                exit(1);
            }
        }
        DWORD chunk = (DWORD)((cap - len > 65536) ? 65536 : cap - len);
        DWORD got = 0;
        if (!ReadFile(out_read, buf + len, chunk, &got, NULL) ||
            got == 0) {
            break;
        }
        len += got;
        if (len > NEXA_HTTP_MAX_BODY + 64) {
            failed = 1;
            break;
        }
    }
    CloseHandle(out_read);
    if (failed) TerminateProcess(pi.hProcess, 1);
    WaitForSingleObject(pi.hProcess, 35000);
    DWORD exit_code = 1;
    GetExitCodeProcess(pi.hProcess, &exit_code);
    if (thread) {
        WaitForSingleObject(thread, 5000);
        CloseHandle(thread);
    }
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);
    if (cfg_handle != INVALID_HANDLE_VALUE) CloseHandle(cfg_handle);
    if (cfg_path[0]) DeleteFileA(cfg_path);
    if (failed || exit_code != 0) {
        free(buf);
        return NULL;
    }
    *out_len = len;
    return buf;
}

#endif /* _WIN32 */

/* `headers` is the borrowed [String] array, or NULL for the plain
 * variants. Invalid headers fail the request before anything is
 * sent, as "" with http_status() == 0. */
static char *nexa_http_request(const char *url, const char *body,
                               char **headers) {
    nexa_http_last_status = 0;
    if (!nexa_http_url_ok(url)) {
        return nexa_make_string("", 0);
    }
    char *config = NULL;
    int has_content_type = 0;
    if (headers) {
        config = nexa_http_build_config(headers, &has_content_type);
        if (!config) {
            return nexa_make_string("", 0);
        }
    }
    size_t len = 0;
    char *raw = nexa_http_run_curl(url, body, config, has_content_type,
                                   &len);
    free(config);
    if (!raw) {
        return nexa_make_string("", 0);
    }
    int64_t status = 0;
    size_t body_len = 0;
    if (!nexa_http_parse_result(raw, len, &status, &body_len) ||
        status == 0) {
        free(raw);
        return nexa_make_string("", 0);
    }
    nexa_http_last_status = status;
    char *result = nexa_make_string(raw, body_len);
    free(raw);
    return result;
}

char *__nexa_http_get(const char *url) {
    return nexa_http_request(url, NULL, NULL);
}

char *__nexa_http_post(const char *url, const char *body) {
    return nexa_http_request(url, body, NULL);
}

char *__nexa_http_get_headers(const char *url, char **headers) {
    return nexa_http_request(url, NULL, headers);
}

char *__nexa_http_post_headers(const char *url, const char *body,
                               char **headers) {
    return nexa_http_request(url, body, headers);
}
