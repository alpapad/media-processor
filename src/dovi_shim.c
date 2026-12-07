/*
 * Reads FFmpeg's Dolby Vision structs with FFmpeg's own headers and accessors (ffmpeg-sys-next has no bindings for
 * libavutil/dovi_meta.h), and copies them into plain structs that src/dovi.rs declares with the same layout.
 * The scaling is libplacebo's pl_map_dovi_metadata (src/include/libplacebo/utils/libav_internal.h): pivots divided by
 * 2^bl_bit_depth, coefficients by 2^coef_log2_denom, the matrices and offsets as doubles of the rationals.
 */
#include <string.h>
#include <libavcodec/codec_par.h>
#include <libavcodec/packet.h>
#include <libavutil/dovi_meta.h>
#include <libavutil/frame.h>

struct mmp_dovi_curve {
    int num_pivots;              /* 0 = no reshaping for this component */
    float pivots[9];             /* sorted, in units of the sample code / 2^bl_bit_depth */
    int method[8];               /* 0 polynomial, 1 MMR */
    float poly[8][3];            /* x^0, x^1, x^2 */
    int mmr_order[8];            /* 1..3 */
    float mmr_constant[8];
    float mmr[8][3][7];
};

struct mmp_dovi {
    int bl_bit_depth;
    int vdr_rpu_profile;
    int disable_residual;
    float ycc_to_rgb[9];         /* "nonlinear": reshaped signal - offset -> L'M'S' (PQ) */
    float ycc_to_rgb_offset[3];
    float rgb_to_lms[9];         /* "linear": composed with the fixed LMS -> BT.2020 matrix */
    struct mmp_dovi_curve comp[3];
};

/* 1 when the frame has Dolby Vision metadata (written to *out), else 0. */
int mmp_dovi_from_frame(const AVFrame *frame, struct mmp_dovi *out)
{
    const AVFrameSideData *sd = av_frame_get_side_data(frame, AV_FRAME_DATA_DOVI_METADATA);
    if (!sd || !sd->data)
        return 0;
    const AVDOVIMetadata *data = (const AVDOVIMetadata *) sd->data;
    const AVDOVIRpuDataHeader *header = av_dovi_get_header(data);
    const AVDOVIDataMapping *mapping = av_dovi_get_mapping(data);
    const AVDOVIColorMetadata *color = av_dovi_get_color(data);

    memset(out, 0, sizeof(*out));
    out->bl_bit_depth = header->bl_bit_depth;
    out->vdr_rpu_profile = header->vdr_rpu_profile;
    out->disable_residual = header->disable_residual_flag;
    for (int i = 0; i < 3; i++)
        out->ycc_to_rgb_offset[i] = (float) av_q2d(color->ycc_to_rgb_offset[i]);
    for (int i = 0; i < 9; i++) {
        out->ycc_to_rgb[i] = (float) av_q2d(color->ycc_to_rgb_matrix[i]);
        out->rgb_to_lms[i] = (float) av_q2d(color->rgb_to_lms_matrix[i]);
    }
    const float pivot_scale = 1.0f / (float) (1 << header->bl_bit_depth);
    const float coef_scale = 1.0f / (float) (1ULL << header->coef_log2_denom);
    for (int c = 0; c < 3; c++) {
        const AVDOVIReshapingCurve *src = &mapping->curves[c];
        struct mmp_dovi_curve *dst = &out->comp[c];
        dst->num_pivots = src->num_pivots > 9 ? 9 : src->num_pivots;
        for (int i = 0; i < dst->num_pivots; i++)
            dst->pivots[i] = pivot_scale * src->pivots[i];
        for (int i = 0; i + 1 < dst->num_pivots; i++) {
            dst->method[i] = src->mapping_idc[i] == AV_DOVI_MAPPING_MMR ? 1 : 0;
            if (dst->method[i] == 0) {
                for (int k = 0; k < 3; k++)
                    dst->poly[i][k] = k <= src->poly_order[i] ? coef_scale * src->poly_coef[i][k] : 0.0f;
            } else {
                dst->mmr_order[i] = src->mmr_order[i];
                dst->mmr_constant[i] = coef_scale * src->mmr_constant[i];
                for (int j = 0; j < src->mmr_order[i] && j < 3; j++)
                    for (int k = 0; k < 7; k++)
                        dst->mmr[i][j][k] = coef_scale * src->mmr_coef[i][j][k];
            }
        }
    }
    return 1;
}

/* Removes the Dolby Vision side data, so that nothing after the conversion applies it again. */
void mmp_dovi_strip(AVFrame *frame)
{
    av_frame_remove_side_data(frame, AV_FRAME_DATA_DOVI_METADATA);
    av_frame_remove_side_data(frame, AV_FRAME_DATA_DOVI_RPU_BUFFER);
}

/* The stream's Dolby Vision configuration record: 1 and the fields when present, else 0. */
int mmp_dovi_conf(const AVCodecParameters *par, int *profile, int *level, int *bl_compat_id, int *el_present)
{
    const AVPacketSideData *sd =
        av_packet_side_data_get(par->coded_side_data, par->nb_coded_side_data, AV_PKT_DATA_DOVI_CONF);
    if (!sd || !sd->data)
        return 0;
    const AVDOVIDecoderConfigurationRecord *rec = (const AVDOVIDecoderConfigurationRecord *) sd->data;
    *profile = rec->dv_profile;
    *level = rec->dv_level;
    *bl_compat_id = rec->dv_bl_signal_compatibility_id;
    *el_present = rec->el_present_flag;
    return 1;
}
