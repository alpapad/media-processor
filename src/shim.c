/*
 * The only C code of the service: it reads the ffmpeg structs, so the Rust code never depends on their layout,
 * and it keeps the ffmpeg log in a buffer (an av_log callback gets a va_list, which stable Rust cannot take).
 * Each function is small; all the logic is in Rust (src/probe.rs).
 */
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>
#include <libavutil/display.h>
#include <libavutil/pixdesc.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

/* ---- log ---- */

static char g_log[32768];
static size_t g_log_len;
static pthread_mutex_t g_log_lock = PTHREAD_MUTEX_INITIALIZER;

static void log_callback(void *avcl, int level, const char *fmt, va_list vl) {
    if (level > av_log_get_level()) {
        return;
    }
    char line[1024];
    int print_prefix = 1;
    av_log_format_line2(avcl, level, fmt, vl, line, sizeof line, &print_prefix);
    size_t n = strlen(line);
    pthread_mutex_lock(&g_log_lock);
    if (g_log_len + n + 1 < sizeof g_log) {
        memcpy(g_log + g_log_len, line, n);
        g_log_len += n;
        g_log[g_log_len] = 0;
    }
    pthread_mutex_unlock(&g_log_lock);
}

/* The log goes to the buffer, never to stdout or stderr. level: AV_LOG_ERROR (16), AV_LOG_WARNING (24), ... */
void mmp_log_capture(int level) {
    av_log_set_level(level);
    av_log_set_callback(log_callback);
}

/* Copies the log (without the final zero) and empties it. Returns the number of bytes copied. */
size_t mmp_log_take(char *out, size_t capacity) {
    pthread_mutex_lock(&g_log_lock);
    size_t n = g_log_len < capacity ? g_log_len : capacity;
    memcpy(out, g_log, n);
    g_log_len = 0;
    g_log[0] = 0;
    pthread_mutex_unlock(&g_log_lock);
    return n;
}

/* ---- probe ---- */

void mmp_strerror(int code, char *out, size_t capacity) {
    av_strerror(code, out, capacity);
}

/* 0 or a negative AVERROR. */
int mmp_open(const char *path, AVFormatContext **out) {
    AVFormatContext *ctx = NULL;
    int ret = avformat_open_input(&ctx, path, NULL, NULL);
    if (ret < 0) {
        return ret;
    }
    ret = avformat_find_stream_info(ctx, NULL);
    if (ret < 0) {
        avformat_close_input(&ctx);
        return ret;
    }
    *out = ctx;
    return 0;
}

void mmp_close(AVFormatContext *ctx) {
    avformat_close_input(&ctx);
}

const char *mmp_format_name(const AVFormatContext *ctx) { return ctx->iformat->name; }
/* Microseconds; INT64_MIN (AV_NOPTS_VALUE) when not known. */
int64_t mmp_duration_us(const AVFormatContext *ctx) { return ctx->duration; }
int64_t mmp_bit_rate(const AVFormatContext *ctx) { return ctx->bit_rate; }
unsigned mmp_stream_count(const AVFormatContext *ctx) { return ctx->nb_streams; }

/* Keep in sync with StreamInfo in src/probe.rs. */
typedef struct {
    int32_t index;
    const char *media_type;      /* "video", "audio", ... or NULL */
    const char *codec;
    int32_t width;
    int32_t height;
    const char *pix_fmt;         /* NULL when unknown */
    const char *color_transfer;  /* NULL when unknown */
    const char *color_primaries; /* NULL when unknown */
    int32_t has_rotation;
    double rotation;             /* degrees clockwise, 0..360 */
    int64_t nb_frames;           /* 0 when unknown */
    int32_t frame_rate_num;
    int32_t frame_rate_den;
    int32_t sample_rate;
    int32_t channels;
    int64_t bit_rate;
} mmp_stream_info_t;

static const int32_t *display_matrix(const AVStream *st) {
    const AVCodecParameters *par = st->codecpar;
#if LIBAVCODEC_VERSION_INT >= AV_VERSION_INT(60, 29, 100)
    const AVPacketSideData *sd = av_packet_side_data_get(par->coded_side_data, par->nb_coded_side_data,
                                                          AV_PKT_DATA_DISPLAYMATRIX);
    if (sd && sd->size >= 9 * 4) {
        return (const int32_t *) sd->data;
    }
#endif
#if LIBAVFORMAT_VERSION_MAJOR < 61
    size_t size = 0;
    const uint8_t *data = av_stream_get_side_data(st, AV_PKT_DATA_DISPLAYMATRIX, &size);
    if (data && size >= 9 * 4) {
        return (const int32_t *) data;
    }
#endif
    return NULL;
}

static const char *known(const char *name) {
    return (name && strcmp(name, "unknown") != 0 && strcmp(name, "reserved") != 0) ? name : NULL;
}

int mmp_stream_info(const AVFormatContext *ctx, unsigned i, mmp_stream_info_t *out) {
    if (i >= ctx->nb_streams) {
        return -1;
    }
    const AVStream *st = ctx->streams[i];
    const AVCodecParameters *par = st->codecpar;
    memset(out, 0, sizeof *out);
    out->index = st->index;
    out->media_type = av_get_media_type_string(par->codec_type);
    out->codec = avcodec_get_name(par->codec_id);
    out->bit_rate = par->bit_rate;
    out->nb_frames = st->nb_frames;
    if (par->codec_type == AVMEDIA_TYPE_VIDEO) {
        out->width = par->width;
        out->height = par->height;
        out->pix_fmt = par->format >= 0 ? av_get_pix_fmt_name((enum AVPixelFormat) par->format) : NULL;
        out->color_transfer = known(av_color_transfer_name(par->color_trc));
        out->color_primaries = known(av_color_primaries_name(par->color_primaries));
        out->frame_rate_num = st->avg_frame_rate.num;
        out->frame_rate_den = st->avg_frame_rate.den;
        const int32_t *matrix = display_matrix(st);
        if (matrix) {
            double degrees = -av_display_rotation_get(matrix);
            if (degrees != degrees) { /* NaN */
                degrees = 0;
            }
            while (degrees < 0) degrees += 360;
            while (degrees >= 360) degrees -= 360;
            out->has_rotation = 1;
            out->rotation = degrees;
        } else {
            const AVDictionaryEntry *tag = av_dict_get(st->metadata, "rotate", NULL, 0);
            if (tag) {
                out->has_rotation = 1;
                out->rotation = atof(tag->value);
            }
        }
    } else if (par->codec_type == AVMEDIA_TYPE_AUDIO) {
        out->sample_rate = par->sample_rate;
#if LIBAVUTIL_VERSION_MAJOR >= 57
        out->channels = par->ch_layout.nb_channels;
#else
        out->channels = par->channels;
#endif
    }
    return 0;
}
