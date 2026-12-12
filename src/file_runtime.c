/* NEXA file runtime: save_text / load_text / split builtins (UI 1.6).
 *
 * Linked into every generated program (UI or not), because these are
 * language-level builtins. Paths are used exactly as the program gives
 * them (relative paths resolve against the process working directory);
 * there is no sandbox. NEXA strings/arrays carry a 24-byte header
 * (len, cap, refcount) before the data; a value points at the data.
 * Returned strings/arrays are fresh heap values with refcount 1: the
 * caller owns them. Arguments are borrowed.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>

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
 * data and silently losing it would be worse). */
void __nexa_save_text(const char *path, const char *text) {
    FILE *f = fopen(path, "wb");
    if (!f) {
        fprintf(stderr, "runtime error: cannot save file '%s'\n", path);
        exit(1);
    }
    size_t len = strlen(text);
    if (len > 0 && fwrite(text, 1, len, f) != len) {
        fprintf(stderr, "runtime error: cannot save file '%s'\n", path);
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
