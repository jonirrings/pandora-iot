// C variadic shims for the prebuilt WICED library (libwifi_6181.a),
// which was built against RT-Thread libc/console functions.
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>

extern void wiced_log_str(const char *s);

static void out_ch(char *out, size_t cap, size_t *pos, char c) {
    if (out && *pos < cap - 1) {
        out[*pos] = c;
    }
    (*pos)++;
}

static void out_str(char *out, size_t cap, size_t *pos, const char *s) {
    if (!s) {
        s = "(null)";
    }
    while (*s) {
        out_ch(out, cap, pos, *s++);
    }
}

static void out_uint(char *out, size_t cap, size_t *pos, unsigned long v,
                     unsigned base, int upper, int width, char pad) {
    char tmp[24];
    int n = 0;
    const char *digits = upper ? "0123456789ABCDEF" : "0123456789abcdef";
    if (v == 0) {
        tmp[n++] = '0';
    } else {
        while (v) {
            tmp[n++] = digits[v % base];
            v /= base;
        }
    }
    while (n < width) {
        tmp[n++] = pad;
    }
    while (n > 0) {
        out_ch(out, cap, pos, tmp[--n]);
    }
}

static int fmt_v(char *out, size_t cap, const char *fmt, va_list ap) {
    size_t pos = 0;
    while (*fmt) {
        if (*fmt != '%') {
            out_ch(out, cap, &pos, *fmt++);
            continue;
        }
        fmt++;
        if (*fmt == '%') {
            out_ch(out, cap, &pos, '%');
            fmt++;
            continue;
        }
        char pad = ' ';
        int width = 0;
        if (*fmt == '0') {
            pad = '0';
            fmt++;
        }
        while (*fmt >= '0' && *fmt <= '9') {
            width = width * 10 + (*fmt - '0');
            fmt++;
        }
        // length modifier
        int is_long = 0;
        if (*fmt == 'l') {
            is_long = 1;
            fmt++;
            if (*fmt == 'l') {
                fmt++;
            }
        }
        switch (*fmt) {
        case 's': {
            const char *s = va_arg(ap, const char *);
            int len = 0;
            if (s) {
                const char *p = s;
                while (*p++) {
                    len++;
                }
            }
            while (len < width) {
                out_ch(out, cap, &pos, ' ');
                width--;
            }
            out_str(out, cap, &pos, s);
            break;
        }
        case 'd':
        case 'i': {
            long v = is_long ? va_arg(ap, long) : (long)va_arg(ap, int);
            unsigned long uv;
            if (v < 0) {
                out_ch(out, cap, &pos, '-');
                uv = (unsigned long)(-v);
                if (width > 0) {
                    width--;
                }
            } else {
                uv = (unsigned long)v;
            }
            out_uint(out, cap, &pos, uv, 10, 0, width, pad);
            break;
        }
        case 'u':
        case 'x':
        case 'X': {
            unsigned long v;
            if (is_long) {
                v = va_arg(ap, unsigned long);
            } else if (*fmt == 'X') {
                v = (unsigned long)va_arg(ap, unsigned int);
            } else {
                v = (unsigned long)va_arg(ap, unsigned int);
            }
            unsigned base = (*fmt == 'u') ? 10 : 16;
            int upper = (*fmt == 'X');
            out_uint(out, cap, &pos, v, base, upper, width, pad);
            break;
        }
        case 'c': {
            char c = (char)va_arg(ap, int);
            out_ch(out, cap, &pos, c);
            break;
        }
        case 'p': {
            void *p = va_arg(ap, void *);
            out_str(out, cap, &pos, "0x");
            out_uint(out, cap, &pos, (unsigned long)(uintptr_t)p, 16, 0, 8, '0');
            break;
        }
        default:
            break;
        }
        if (*fmt) {
            fmt++;
        }
    }
    if (out && cap > 0) {
        out[pos < cap ? pos : cap - 1] = '\0';
    }
    return (int)pos;
}

int rt_snprintf(char *buf, size_t size, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = fmt_v(buf, size, fmt, ap);
    va_end(ap);
    return r;
}

int rt_kprintf(const char *fmt, ...) {
    char buf[256];
    va_list ap;
    va_start(ap, fmt);
    fmt_v(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    wiced_log_str(buf);
    return 0;
}

int printf(const char *fmt, ...) {
    char buf[256];
    va_list ap;
    va_start(ap, fmt);
    fmt_v(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    wiced_log_str(buf);
    return 0;
}

int puts(const char *s) {
    wiced_log_str(s);
    wiced_log_str("\n");
    return 0;
}
