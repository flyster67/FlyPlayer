#define MA_NO_ENCODING
#define MA_NO_GENERATION
#define MA_NO_ENGINE
#define MA_NO_NODE_GRAPH
#define MA_NO_RESOURCE_MANAGER
#define MA_NO_NULL
static int fp_wants_playback(void);
#define MA_DEVICE_START_ALLOWED fp_wants_playback
#define MINIAUDIO_IMPLEMENTATION
/* Leave runtime linking and the WAV, FLAC and MP3 decoders enabled. */
#include "miniaudio.h"

#include <float.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

enum {
    FP_MA_MODE_NONE = 0,
    FP_MA_MODE_FILE = 1,
    FP_MA_MODE_PCM = 2,
    FP_MA_SAMPLE_RATE = 48000,
    FP_MA_CHANNELS = 2,
    FP_MA_RING_FRAMES = 65536,
    FP_MA_PREFIX_FRAMES = 16384,
    FP_MA_REBUFFER_FRAMES = 12288,
    FP_MA_VOLUME_RAMP_FRAMES = 576
};

typedef void (*fp_ma_eof_callback)(void*);

static ma_context fp_context;
static ma_device fp_device;
static ma_pcm_rb fp_ring;
static ma_bool32 fp_ring_initialized;
static ma_atomic_bool32 fp_pcm_rebuffering;
static ma_mutex fp_decoder_mutex;
static ma_decoder* fp_decoder;

/* One bounded successor. Control fills it before publishing ready. Only the
   callback consumes it, including while the UI is still observing old EOF. */
static ma_pcm_rb fp_prefix;
static float* fp_prefix_samples;
static ma_atomic_bool32 fp_ready;
static ma_atomic_bool32 fp_draining;
static ma_atomic_bool32 fp_transition;
static ma_atomic_uint64 fp_previous_frames;
static ma_bool32 fp_initialized;


/* Serialize control/producer calls; the audio thread never takes this lock. */
static ma_atomic_spinlock fp_control_lock;
static ma_atomic_int32 fp_mode;
static ma_atomic_uint64 fp_played_frames;
static ma_atomic_bool32 fp_eof;
static ma_atomic_bool32 fp_producer_eof;
/* App intent survives a route change. Backend notifications never grant it. */
static ma_atomic_bool32 fp_playing;
static ma_atomic_bool32 fp_device_lost;
static int fp_wants_playback(void)
{
    return ma_atomic_bool32_get(&fp_playing);
}
static ma_atomic_float fp_volume = { 1.0f };
static float fp_current_gain = 1.0f;
static float fp_ramp_target = 1.0f;
static float fp_ramp_start = 1.0f;
static ma_uint32 fp_ramp_remaining;

typedef struct { double b0, b1, b2, a0, a1, a2; } fp_biquad_coeffs;
typedef struct {
    ma_biquad bands[5];
    union { double alignment; uint8_t bytes[64]; } heap[5];
    float preamp_gain;
} fp_eq_state;
static fp_eq_state* fp_eq;
static ma_atomic_bool32 fp_eq_active;
static ma_atomic_spinlock fp_eq_lock;

void fp_ma_clear_eq(void)
{
    ma_atomic_bool32_set(&fp_eq_active, MA_FALSE);
    ma_atomic_spinlock_lock(&fp_eq_lock);
    free(fp_eq);
    fp_eq = NULL;
    ma_atomic_spinlock_unlock(&fp_eq_lock);
}

int32_t fp_ma_set_eq(const fp_biquad_coeffs* coeffs, float preamp_gain)
{
    unsigned band;
    ma_bool32 fresh;
    if (coeffs == NULL) { fp_ma_clear_eq(); return 0; }
    ma_atomic_spinlock_lock(&fp_eq_lock);
    fresh = fp_eq == NULL;
    if (fresh) fp_eq = (fp_eq_state*)calloc(1, sizeof(*fp_eq));
    if (!fp_eq) { ma_atomic_spinlock_unlock(&fp_eq_lock); return -1; }
    for (band = 0; band < 5; ++band) {
        const fp_biquad_coeffs* coeff = &coeffs[band];
        ma_biquad_config config = ma_biquad_config_init(ma_format_f32, 2,
            coeff->b0, coeff->b1, coeff->b2, coeff->a0, coeff->a1, coeff->a2);
        size_t heap_size;
        ma_result result = ma_biquad_get_heap_size(&config, &heap_size);
        if (result == MA_SUCCESS && heap_size <= sizeof(fp_eq->heap[band])) {
            result = fresh ? ma_biquad_init_preallocated(&config, fp_eq->heap[band].bytes, &fp_eq->bands[band])
                           : ma_biquad_reinit(&config, &fp_eq->bands[band]);
        } else { result = MA_INVALID_ARGS; }
        if (result != MA_SUCCESS) {
            ma_atomic_bool32_set(&fp_eq_active, MA_FALSE);
            free(fp_eq);
            fp_eq = NULL;
            ma_atomic_spinlock_unlock(&fp_eq_lock);
            return result;
        }
    }
    fp_eq->preamp_gain = preamp_gain;
    ma_atomic_bool32_set(&fp_eq_active, MA_TRUE);
    ma_atomic_spinlock_unlock(&fp_eq_lock);
    return 0;
}

int32_t fp_ma_eq_is_allocated(void)
{
    int32_t allocated;
    ma_atomic_spinlock_lock(&fp_eq_lock);
    allocated = fp_eq != NULL;
    ma_atomic_spinlock_unlock(&fp_eq_lock);
    return allocated;
}

/* Publish the callback/userdata pair atomically, including its lifetime. */
static ma_atomic_spinlock fp_callback_lock;
static fp_ma_eof_callback fp_eof_callback;
static void* fp_eof_userdata;

static void fp_clear_progress(void)
{
    /* Reset both channels' filter delays on discontinuities, keeping
       them across pause/resume and gapless adoption. */
    ma_atomic_spinlock_lock(&fp_eq_lock);
    if (fp_eq) memset(fp_eq->heap, 0, sizeof(fp_eq->heap));
    ma_atomic_spinlock_unlock(&fp_eq_lock);
    ma_atomic_bool32_set(&fp_ready, MA_FALSE);
    ma_atomic_bool32_set(&fp_draining, MA_FALSE);
    ma_atomic_bool32_set(&fp_transition, MA_FALSE);
    ma_atomic_uint64_set(&fp_played_frames, 0);
    ma_atomic_bool32_set(&fp_eof, MA_FALSE);
    ma_atomic_bool32_set(&fp_producer_eof, MA_FALSE);
    ma_atomic_bool32_set(&fp_pcm_rebuffering, MA_FALSE);
}

static void fp_finish(void)
{
    if (ma_atomic_bool32_exchange(&fp_eof, MA_TRUE)) {
        return;
    }
    ma_atomic_spinlock_lock(&fp_callback_lock);
    if (ma_atomic_bool32_exchange(&fp_ready, MA_FALSE)) {
        ma_atomic_uint64_set(&fp_previous_frames, ma_atomic_uint64_get(&fp_played_frames));
        ma_atomic_uint64_set(&fp_played_frames, 0);
        ma_atomic_bool32_set(&fp_draining, MA_TRUE);
        ma_atomic_bool32_set(&fp_transition, MA_TRUE);
    } else {
        ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    }
    /* Must return promptly and NEVER call any fp_ma_* function. */
    if (fp_eof_callback != NULL) {
        fp_eof_callback(fp_eof_userdata);
    }
    ma_atomic_spinlock_unlock(&fp_callback_lock);
}

static ma_uint32 fp_read_ring(ma_pcm_rb* ring, float* output, ma_uint32 frames)
{
    ma_uint32 done = 0;
    while (done < frames) {
        ma_uint32 count = frames - done;
        void* source = NULL;
        if (ma_pcm_rb_acquire_read(ring, &count, &source) != MA_SUCCESS || !count) break;
        memcpy(output + (size_t)done * FP_MA_CHANNELS, source,
               (size_t)count * FP_MA_CHANNELS * sizeof(float));
        if (ma_pcm_rb_commit_read(ring, count) != MA_SUCCESS) break;
        done += count;
    }
    ma_atomic_uint64_fetch_add(&fp_played_frames, done);
    return done;
}

static void fp_data_callback(ma_device* device, void* output, const void* input,
                             ma_uint32 frame_count)
{
    float* samples = (float*)output;
    ma_uint32 done = 0;
    size_t i;
    float volume;
    (void)device;
    (void)input;
    if (output == NULL || frame_count == 0) return;
    memset(output, 0, (size_t)frame_count * FP_MA_CHANNELS * sizeof(float));

    while (done < frame_count && fp_wants_playback()) {
        float* out = samples + (size_t)done * FP_MA_CHANNELS;
        ma_uint32 remaining = frame_count - done;
        ma_int32 mode;
        if (ma_atomic_bool32_get(&fp_draining)) {
            ma_atomic_spinlock_lock(&fp_callback_lock);
            if (fp_prefix_samples && ma_atomic_bool32_get(&fp_draining)) {
                done += fp_read_ring(&fp_prefix, out, remaining);
            }
            if (!fp_prefix_samples || !ma_pcm_rb_available_read(&fp_prefix)) {
                ma_atomic_bool32_set(&fp_draining, MA_FALSE);
                free(fp_prefix_samples);
                fp_prefix_samples = NULL;
            }
            ma_atomic_spinlock_unlock(&fp_callback_lock);
            continue;
        }
        /* Adoption publishes the continuation before clearing EOF. */
        if (ma_atomic_bool32_get(&fp_eof)) break;
        mode = ma_atomic_int32_get(&fp_mode);
        if (mode == FP_MA_MODE_FILE) {
            ma_uint64 count = 0;
            ma_result result;
            ma_mutex_lock(&fp_decoder_mutex);
            result = ma_decoder_read_pcm_frames(fp_decoder, out, remaining, &count);
            ma_atomic_uint64_fetch_add(&fp_played_frames, count);
            done += (ma_uint32)count;
            if (result == MA_AT_END || count < remaining) fp_finish();
            ma_mutex_unlock(&fp_decoder_mutex);
        } else if (mode == FP_MA_MODE_PCM) {
            if (ma_atomic_bool32_get(&fp_pcm_rebuffering)) {
                if (!ma_atomic_bool32_get(&fp_producer_eof) &&
                    ma_pcm_rb_available_read(&fp_ring) < FP_MA_REBUFFER_FRAMES) break;
                ma_atomic_bool32_set(&fp_pcm_rebuffering, MA_FALSE);
            }
            done += fp_read_ring(&fp_ring, out, remaining);
            if (ma_atomic_bool32_get(&fp_producer_eof)) {
                if (!ma_pcm_rb_available_read(&fp_ring)) fp_finish();
            } else if (done < frame_count) {
                ma_atomic_bool32_set(&fp_pcm_rebuffering, MA_TRUE);
                break;
            }
        } else {
            break;
        }
    }
    if (ma_atomic_bool32_get(&fp_eq_active)) {
        unsigned band;
        ma_atomic_spinlock_lock(&fp_eq_lock);
        if (fp_eq) {
            if (fp_eq->preamp_gain != 1.0f) {
                for (i = 0; i < (size_t)frame_count * 2; ++i) samples[i] *= fp_eq->preamp_gain;
            }
            for (band = 0; band < 5; ++band)
                ma_biquad_process_pcm_frames(&fp_eq->bands[band], samples, samples, frame_count);
        }
        ma_atomic_spinlock_unlock(&fp_eq_lock);
    }
    volume = ma_atomic_float_get(&fp_volume);
    if (volume != fp_ramp_target) {
        fp_ramp_start = fp_current_gain;
        fp_ramp_target = volume;
        fp_ramp_remaining = FP_MA_VOLUME_RAMP_FRAMES;
    }
    if (fp_ramp_remaining) {
        for (i = 0; i < frame_count; ++i) {
            if (fp_ramp_remaining) {
                if (--fp_ramp_remaining == 0) {
                    fp_current_gain = fp_ramp_target;
                } else {
                    float t = (float)(FP_MA_VOLUME_RAMP_FRAMES - fp_ramp_remaining) / (float)FP_MA_VOLUME_RAMP_FRAMES;
                    fp_current_gain = fp_ramp_start + (fp_ramp_target - fp_ramp_start) * t;
                }
            }
            samples[i * 2] *= fp_current_gain;
            samples[i * 2 + 1] *= fp_current_gain;
        }
    } else if (fp_current_gain != 1.0f) {
        for (i = 0; i < (size_t)frame_count * 2; ++i) samples[i] *= fp_current_gain;
    }
}

static void fp_notification_callback(const ma_device_notification* notification)
{
#ifdef MA_HAS_ALSA
    /* Explicit stop clears intent first. Unexpected ALSA stops are fatal. */
    if (notification->type == ma_device_notification_type_stopped && fp_wants_playback() &&
        notification->pDevice->pContext->backend == ma_backend_alsa) {
        ma_atomic_bool32_set(&fp_device_lost, MA_TRUE);
    }
#else
    (void)notification;
#endif
}

/* The caller holds fp_control_lock for all lifecycle helpers. */
static ma_bool32 fp_ensure_ring_locked(void)
{
    if (!fp_ring_initialized) {
        fp_ring_initialized = ma_pcm_rb_init(ma_format_f32, FP_MA_CHANNELS, FP_MA_RING_FRAMES,
                                             NULL, NULL, &fp_ring) == MA_SUCCESS;
    }
    return fp_ring_initialized;
}

static void fp_free_ring_locked(void)
{
    if (fp_ring_initialized) {
        ma_pcm_rb_uninit(&fp_ring);
        fp_ring_initialized = MA_FALSE;
    }
}

static ma_result fp_init_locked(void)
{
    ma_result result;
    ma_device_config config;

    if (fp_initialized) {
        return MA_SUCCESS;
    }
    fp_ramp_start = fp_current_gain = fp_ramp_target = ma_atomic_float_get(&fp_volume);
    fp_ramp_remaining = 0;
    result = ma_mutex_init(&fp_decoder_mutex);
    if (result != MA_SUCCESS) {
        return result;
    }
    result = ma_context_init(NULL, 0, NULL, &fp_context);
    if (result != MA_SUCCESS) {
        ma_mutex_uninit(&fp_decoder_mutex);
        return result;
    }

    config = ma_device_config_init(ma_device_type_playback);
    config.playback.format = ma_format_f32;
    config.playback.channels = FP_MA_CHANNELS;
    config.sampleRate = FP_MA_SAMPLE_RATE;
    config.dataCallback = fp_data_callback;
    config.notificationCallback = fp_notification_callback;
    result = ma_device_init(&fp_context, &config, &fp_device);
    if (result != MA_SUCCESS) {
        ma_context_uninit(&fp_context);
        ma_mutex_uninit(&fp_decoder_mutex);
        return result;
    }
    fp_initialized = MA_TRUE;
    return MA_SUCCESS;
}

static ma_result fp_stop_locked(void)
{
    ma_result result = MA_SUCCESS;
    ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    if (fp_initialized) {
        result = ma_device_stop(&fp_device);
    }
    return result;
}

#ifdef __cplusplus
extern "C" {
#endif

void fp_ma_close_decoder(ma_decoder* decoder)
{
    if (decoder) {
        ma_decoder_uninit(decoder);
        free(decoder);
    }
}

static void fp_close_decoder_locked(void)
{
    fp_ma_close_decoder(fp_decoder);
    fp_decoder = NULL;
}

#ifdef _WIN32
ma_decoder* fp_ma_open_decoder(const wchar_t* path)
#else
ma_decoder* fp_ma_open_decoder(const char* path)
#endif
{
    ma_decoder_config config = ma_decoder_config_init(ma_format_f32, FP_MA_CHANNELS, FP_MA_SAMPLE_RATE);
    ma_decoder* decoder = (ma_decoder*)malloc(sizeof(ma_decoder));
    ma_result result;
    if (!decoder) return NULL;
#ifdef _WIN32
    result = ma_decoder_init_file_w(path, &config, decoder);
#else
    result = ma_decoder_init_file(path, &config, decoder);
#endif
    if (result != MA_SUCCESS) {
        free(decoder);
        return NULL;
    }
    return decoder;
}

double fp_ma_probe_duration(ma_decoder* decoder)
{
    ma_uint64 frames = 0;
    return ma_decoder_get_length_in_pcm_frames(decoder, &frames) == MA_SUCCESS
        ? (double)frames / FP_MA_SAMPLE_RATE : 0.0;
}

uint32_t fp_ma_decode_prefix(ma_decoder* decoder, float* samples, uint32_t frames)
{
    ma_uint64 count = 0;
    ma_result result = ma_decoder_read_pcm_frames(decoder, samples, frames, &count);
    return result == MA_SUCCESS || result == MA_AT_END ? (uint32_t)count : 0;
}

int32_t fp_ma_prepare_prefix(const float* samples, uint32_t frames)
{
    void* destination;
    ma_uint32 count = frames;
    int32_t result = 0;
    ma_atomic_spinlock_lock(&fp_control_lock);
    ma_atomic_spinlock_lock(&fp_callback_lock);
    if (!frames || frames > FP_MA_PREFIX_FRAMES || ma_atomic_bool32_get(&fp_ready) ||
        ma_atomic_bool32_get(&fp_draining) || ma_atomic_bool32_get(&fp_eof)) goto end;
    if (!fp_prefix_samples) fp_prefix_samples = (float*)malloc(FP_MA_PREFIX_FRAMES * FP_MA_CHANNELS * sizeof(float));
    if (!fp_prefix_samples) goto end;
    if (ma_pcm_rb_init(ma_format_f32, FP_MA_CHANNELS, FP_MA_PREFIX_FRAMES,
                       fp_prefix_samples, NULL, &fp_prefix) != MA_SUCCESS) goto end;
    if (ma_pcm_rb_acquire_write(&fp_prefix, &count, &destination) != MA_SUCCESS || count != frames) goto end;
    memcpy(destination, samples, frames * FP_MA_CHANNELS * sizeof(float));
    if (ma_pcm_rb_commit_write(&fp_prefix, count) != MA_SUCCESS) goto end;
    ma_atomic_bool32_set(&fp_ready, MA_TRUE);
    result = 1;
end:
    if (!result && !ma_atomic_bool32_get(&fp_ready) && !ma_atomic_bool32_get(&fp_draining)) {
        free(fp_prefix_samples);
        fp_prefix_samples = NULL;
    }
    ma_atomic_spinlock_unlock(&fp_callback_lock);
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return result;
}

void fp_ma_cancel_prefix(void)
{
    ma_atomic_spinlock_lock(&fp_control_lock);
    ma_atomic_spinlock_lock(&fp_callback_lock);
    ma_atomic_bool32_set(&fp_ready, MA_FALSE);
    if (ma_atomic_bool32_exchange(&fp_transition, MA_FALSE)) {
        ma_atomic_bool32_set(&fp_draining, MA_FALSE);
        ma_atomic_uint64_set(&fp_played_frames, ma_atomic_uint64_get(&fp_previous_frames));
        ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    }
    ma_atomic_bool32_set(&fp_draining, MA_FALSE);
    free(fp_prefix_samples);
    fp_prefix_samples = NULL;
    ma_atomic_spinlock_unlock(&fp_callback_lock);
    ma_atomic_spinlock_unlock(&fp_control_lock);
}

int32_t fp_ma_transitioned(void)
{
    return ma_atomic_bool32_get(&fp_transition);
}

/* Until adoption, old EOF prevents any callback access to fp_decoder/fp_ring.
   Transfer ownership only on success. Never restart the device at this point. */
int32_t fp_ma_adopt_prefix(ma_decoder* decoder)
{
    if (!ma_atomic_bool32_get(&fp_transition)) return 0;
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (!decoder && !fp_ensure_ring_locked()) {
        ma_atomic_spinlock_unlock(&fp_control_lock);
        return 0;
    }
    ma_mutex_lock(&fp_decoder_mutex);
    fp_close_decoder_locked();
    fp_decoder = decoder;
    if (!decoder) ma_pcm_rb_reset(&fp_ring);
    ma_atomic_int32_set(&fp_mode, decoder ? FP_MA_MODE_FILE : FP_MA_MODE_PCM);
    ma_atomic_bool32_set(&fp_pcm_rebuffering, MA_FALSE);
    ma_atomic_bool32_set(&fp_producer_eof, MA_FALSE);
    ma_atomic_bool32_set(&fp_transition, MA_FALSE);
    ma_atomic_bool32_set(&fp_eof, MA_FALSE);
    ma_mutex_unlock(&fp_decoder_mutex);
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return 1;
}

int32_t fp_ma_init(void)
{
    ma_result result;
    ma_atomic_spinlock_lock(&fp_control_lock);
    result = fp_init_locked();
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return (int32_t)result;
}

void fp_ma_set_eof_callback(void (*callback)(void*), void* userdata)
{
    /* Returning also guarantees that the previous callback has finished. */
    ma_atomic_spinlock_lock(&fp_callback_lock);
    fp_eof_callback = callback;
    fp_eof_userdata = userdata;
    ma_atomic_spinlock_unlock(&fp_callback_lock);
}

void fp_ma_uninit(void)
{
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (fp_initialized) {
        fp_stop_locked();
        /* Uninit joins the audio thread even if stopping the backend failed. */
        ma_device_uninit(&fp_device);
        ma_atomic_int32_set(&fp_mode, FP_MA_MODE_NONE);
        fp_free_ring_locked();
        ma_mutex_lock(&fp_decoder_mutex);
        fp_close_decoder_locked();
        ma_mutex_unlock(&fp_decoder_mutex);
        ma_mutex_uninit(&fp_decoder_mutex);
        ma_context_uninit(&fp_context);
        fp_initialized = MA_FALSE;
    }
    ma_atomic_int32_set(&fp_mode, FP_MA_MODE_NONE);
    ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    ma_atomic_bool32_set(&fp_device_lost, MA_FALSE);
    fp_free_ring_locked();
    ma_atomic_spinlock_lock(&fp_callback_lock);
    free(fp_prefix_samples);
    fp_prefix_samples = NULL;
    ma_atomic_spinlock_unlock(&fp_callback_lock);
    fp_ma_clear_eq();
    fp_ramp_start = fp_current_gain = fp_ramp_target = ma_atomic_float_get(&fp_volume);
    fp_ramp_remaining = 0;
    fp_clear_progress();
    fp_ma_set_eof_callback(NULL, NULL);
    ma_atomic_spinlock_unlock(&fp_control_lock);
}

int32_t fp_ma_start(void)
{
    ma_result result;
    ma_atomic_spinlock_lock(&fp_control_lock);
    result = fp_init_locked();
    if (result == MA_SUCCESS) {
        if (ma_atomic_int32_get(&fp_mode) == FP_MA_MODE_NONE) {
            result = MA_INVALID_OPERATION;
        } else if (ma_atomic_bool32_get(&fp_eof)) {
            result = MA_AT_END;
        } else {
            /* Starting may synchronously prime the device and detect EOF. */
            ma_atomic_bool32_set(&fp_playing, MA_TRUE);
            result = ma_device_start(&fp_device);
            if (result != MA_SUCCESS) {
                ma_atomic_bool32_set(&fp_playing, MA_FALSE);
            }
        }
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return (int32_t)result;
}

int32_t fp_ma_stop(void)
{
    ma_result result;
    ma_atomic_spinlock_lock(&fp_control_lock);
    result = fp_stop_locked();
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return (int32_t)result;
}

void fp_ma_set_volume(float volume)
{
    /* The comparison also maps NaN to silence. Infinities clamp normally. */
    if (!(volume >= 0.0f)) {
        volume = 0.0f;
    } else if (volume > 1.0f) {
        volume = 1.0f;
    }
    ma_atomic_float_set(&fp_volume, volume);
}

int32_t fp_ma_load_file(ma_decoder* decoder)
{
    ma_result result;
    ma_atomic_spinlock_lock(&fp_control_lock);
    result = fp_init_locked();
    if (result == MA_SUCCESS) result = fp_stop_locked();
    if (result == MA_SUCCESS) {
        ma_mutex_lock(&fp_decoder_mutex);
        fp_close_decoder_locked();
        fp_free_ring_locked();
        fp_clear_progress();
        fp_decoder = decoder;
        ma_atomic_int32_set(&fp_mode, FP_MA_MODE_FILE);
        ma_mutex_unlock(&fp_decoder_mutex);
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return (int32_t)result;
}

void fp_ma_unload_file(void)
{
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (fp_initialized && fp_stop_locked() == MA_SUCCESS) {
        ma_mutex_lock(&fp_decoder_mutex);
        fp_close_decoder_locked();
        ma_atomic_int32_set(&fp_mode, FP_MA_MODE_NONE);
        fp_free_ring_locked();
        fp_clear_progress();
        ma_mutex_unlock(&fp_decoder_mutex);
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
}

int32_t fp_ma_seek_seconds(double seconds)
{
    ma_result result = MA_INVALID_OPERATION;
    ma_uint64 frame;

    /* Reject NaN/infinity and values whose conversion would overflow. */
    if (seconds != seconds || seconds < -DBL_MAX ||
        seconds >= (double)UINT64_MAX / FP_MA_SAMPLE_RATE) {
        return (int32_t)MA_INVALID_ARGS;
    }
    if (seconds < 0.0) {
        seconds = 0.0;
    }
    frame = (ma_uint64)(seconds * FP_MA_SAMPLE_RATE + 0.5);
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (fp_initialized && ma_atomic_int32_get(&fp_mode) == FP_MA_MODE_FILE) {
        ma_mutex_lock(&fp_decoder_mutex);
        result = ma_decoder_seek_to_pcm_frame(fp_decoder, frame);
        if (result == MA_SUCCESS) {
            fp_clear_progress();
            ma_atomic_uint64_set(&fp_played_frames, frame);
            ma_atomic_bool32_set(&fp_eof, MA_FALSE);
        }
        ma_mutex_unlock(&fp_decoder_mutex);
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return (int32_t)result;
}

double fp_ma_get_position(void)
{
    if (ma_atomic_bool32_get(&fp_transition)) return (double)ma_atomic_uint64_get(&fp_previous_frames) / FP_MA_SAMPLE_RATE;
    return ma_atomic_int32_get(&fp_mode) != FP_MA_MODE_NONE
        ? (double)ma_atomic_uint64_get(&fp_played_frames) / FP_MA_SAMPLE_RATE : 0.0;
}

void fp_ma_pcm_reset(void)
{
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (fp_init_locked() == MA_SUCCESS && fp_stop_locked() == MA_SUCCESS) {
        ma_mutex_lock(&fp_decoder_mutex);
        fp_close_decoder_locked();
        ma_atomic_int32_set(&fp_mode, FP_MA_MODE_NONE);
        fp_clear_progress();
        if (fp_ensure_ring_locked()) {
            ma_pcm_rb_reset(&fp_ring);
            ma_atomic_int32_set(&fp_mode, FP_MA_MODE_PCM);
        }
        ma_mutex_unlock(&fp_decoder_mutex);
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
}

uint32_t fp_ma_pcm_push(const float* samples, uint32_t sample_count)
{
    ma_uint32 frames_written = 0;
    ma_uint32 frames = sample_count / FP_MA_CHANNELS;
    if (samples == NULL || sample_count % FP_MA_CHANNELS != 0) {
        return 0;
    }
    /* Bound each acquire to the ring size, including on 32-bit platforms. */
    if (frames > FP_MA_RING_FRAMES) {
        frames = FP_MA_RING_FRAMES;
    }
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (fp_ring_initialized && ma_atomic_int32_get(&fp_mode) == FP_MA_MODE_PCM &&
        !ma_atomic_bool32_get(&fp_producer_eof)) {
        while (frames_written < frames) {
            ma_uint32 count = frames - frames_written;
            void* destination = NULL;
            if (ma_pcm_rb_acquire_write(&fp_ring, &count, &destination) != MA_SUCCESS || count == 0) {
                break;
            }
            memcpy(destination, samples + (size_t)frames_written * FP_MA_CHANNELS,
                   (size_t)count * FP_MA_CHANNELS * sizeof(float));
            if (ma_pcm_rb_commit_write(&fp_ring, count) != MA_SUCCESS) {
                break;
            }
            frames_written += count;
        }
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return frames_written * FP_MA_CHANNELS;
}

void fp_ma_pcm_mark_eof(void)
{
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (fp_ring_initialized && ma_atomic_int32_get(&fp_mode) == FP_MA_MODE_PCM) {
        ma_atomic_bool32_set(&fp_producer_eof, MA_TRUE);
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
}

uint32_t fp_ma_pcm_buffered_frames(void)
{
    ma_uint32 frames = 0;
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (fp_ring_initialized && ma_atomic_int32_get(&fp_mode) == FP_MA_MODE_PCM) {
        frames = ma_pcm_rb_available_read(&fp_ring);
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return frames;
}

uint64_t fp_ma_pcm_played_frames(void)
{
    return ma_atomic_int32_get(&fp_mode) == FP_MA_MODE_PCM
        ? ma_atomic_uint64_get(&fp_played_frames) : 0;
}

int32_t fp_ma_is_eof(void)
{
    return (int32_t)ma_atomic_bool32_get(&fp_eof);
}

int32_t fp_ma_device_lost(void)
{
    return ma_atomic_bool32_get(&fp_device_lost);
}

int32_t fp_ma_is_playing(void)
{
    return (int32_t)ma_atomic_bool32_get(&fp_playing);
}

int32_t fp_ma_mode(void)
{
    return ma_atomic_int32_get(&fp_mode);
}

#ifdef MA_HAS_ALSA
/* Exercise an invalid descriptor and the stopped notification without hardware. */
int32_t fp_ma_test_disconnect(void)
{
    struct pollfd descriptors[2] = { { -1, POLLIN, 0 }, { INT32_MAX, POLLOUT, 0 } };
    ma_device_notification stopped;
    if (fp_initialized) return 0;
    if (ma_device_wait__alsa(&fp_device, NULL, descriptors, 2, POLLOUT) != MA_NO_DEVICE) return 0;
    fp_context.backend = ma_backend_alsa;
    fp_device.pContext = &fp_context;
    stopped = ma_device_notification_init(&fp_device, ma_device_notification_type_stopped);
    fp_notification_callback(&stopped);
    if (fp_ma_device_lost()) return 0;
    ma_atomic_bool32_set(&fp_playing, MA_TRUE);
    fp_notification_callback(&stopped);
    ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    return 1;
}
#endif

/* Device-free callback fixture used by the Rust tests. The caller holds the
   singleton and supplies complete stereo frames. */
int32_t fp_ma_test_volume_ramp(float start_gain, float target_gain, float* output, uint32_t frames)
{
    uint32_t frame;
    float pcm[2] = { 1.0f, 1.0f };
    if (fp_initialized || !output || !fp_ensure_ring_locked()) return -1;
    fp_ma_clear_eq();
    fp_clear_progress();
    ma_atomic_int32_set(&fp_mode, FP_MA_MODE_PCM);
    ma_atomic_bool32_set(&fp_playing, MA_TRUE);
    fp_ramp_start = fp_current_gain = fp_ramp_target = start_gain;
    fp_ramp_remaining = 0;
    ma_atomic_float_set(&fp_volume, target_gain);
    for (frame = 0; frame < frames; ++frame) {
        ma_atomic_bool32_set(&fp_pcm_rebuffering, MA_FALSE);
        fp_ma_pcm_push(pcm, 2);
        fp_data_callback(NULL, output + frame * 2, NULL, 1);
    }
    fp_ma_uninit();
    ma_atomic_float_set(&fp_volume, 1.0f);
    fp_ramp_start = fp_current_gain = fp_ramp_target = 1.0f;
    return 0;
}

int32_t fp_ma_test_eq(ma_decoder* decoder, float* samples, uint32_t frames)
{
    if (decoder != NULL) {
        if (fp_initialized || !samples || ma_mutex_init(&fp_decoder_mutex) != MA_SUCCESS) return -1;
        fp_clear_progress();
        fp_decoder = decoder; /* Borrow for one callback. */
        ma_atomic_int32_set(&fp_mode, FP_MA_MODE_FILE);
        ma_atomic_bool32_set(&fp_playing, MA_TRUE);
        fp_data_callback(NULL, samples, NULL, frames);
        ma_atomic_bool32_set(&fp_playing, MA_FALSE);
        ma_atomic_int32_set(&fp_mode, FP_MA_MODE_NONE);
        fp_decoder = NULL;
        ma_mutex_uninit(&fp_decoder_mutex);
        return 0;
    }
    if (fp_initialized || !samples || frames > FP_MA_RING_FRAMES || !fp_ensure_ring_locked()) return -1;
    fp_clear_progress();
    ma_atomic_int32_set(&fp_mode, FP_MA_MODE_PCM);
    if (fp_ma_pcm_push(samples, frames * FP_MA_CHANNELS) != frames * FP_MA_CHANNELS) return -1;
    ma_atomic_bool32_set(&fp_playing, MA_TRUE);
    fp_data_callback(NULL, samples, NULL, frames);
    ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    return 0;
}

int32_t fp_ma_test_render(float* output, uint32_t split, uint32_t first_frames, int32_t cancel)
{
    float first[16], next[16];
    unsigned i;
    int32_t transitioned;
    if (fp_initialized || first_frames > 8 || split > 8 || !fp_ensure_ring_locked()) return -1;
    for (i = 0; i < 16; ++i) {
        first[i] = 0.5f;
        next[i] = -0.5f;
    }
    fp_clear_progress();
    ma_atomic_int32_set(&fp_mode, FP_MA_MODE_PCM);
    fp_ma_pcm_push(first, first_frames * 2);
    fp_ma_pcm_mark_eof();
    fp_ma_prepare_prefix(next, 8);
    if (cancel) fp_ma_cancel_prefix();
    ma_atomic_bool32_set(&fp_playing, cancel != 2);
    fp_data_callback(NULL, output, NULL, split);
    fp_data_callback(NULL, output + split * 2, NULL, 8 - split);
    transitioned = fp_ma_transitioned();
    if (cancel == 2 && ma_atomic_uint64_get(&fp_played_frames)) transitioned = -1;
    ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    fp_free_ring_locked();
    ma_atomic_int32_set(&fp_mode, FP_MA_MODE_NONE);
    fp_clear_progress();
    return transitioned;
}

#ifdef __cplusplus
}
#endif
