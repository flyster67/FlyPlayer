#define MA_NO_ENCODING
#define MA_NO_GENERATION
#define MA_NO_ENGINE
#define MA_NO_NODE_GRAPH
#define MA_NO_RESOURCE_MANAGER
#define MINIAUDIO_IMPLEMENTATION
/* Leave runtime linking and the WAV, FLAC and MP3 decoders enabled. */
#include "miniaudio.h"

#include <float.h>
#include <stdint.h>
#include <string.h>

enum {
    FP_MA_MODE_NONE = 0,
    FP_MA_MODE_FILE = 1,
    FP_MA_MODE_PCM = 2,
    FP_MA_SAMPLE_RATE = 48000,
    FP_MA_CHANNELS = 2,
    FP_MA_RING_FRAMES = 65536,
    FP_MA_REBUFFER_FRAMES = 12288
};

typedef void (*fp_ma_eof_callback)(void*);

static ma_context fp_context;
static ma_device fp_device;
static ma_pcm_rb fp_ring;
static ma_bool32 fp_ring_initialized;
static ma_atomic_bool32 fp_pcm_rebuffering;
static ma_mutex fp_decoder_mutex;
static ma_decoder fp_decoder;
static ma_bool32 fp_initialized;
static ma_bool32 fp_decoder_initialized;

/* Serialize control/producer calls; the audio thread never takes this lock. */
static ma_atomic_spinlock fp_control_lock;
static ma_atomic_int32 fp_mode;
static ma_atomic_uint64 fp_total_frames;
static ma_atomic_uint64 fp_played_frames;
static ma_atomic_bool32 fp_eof;
static ma_atomic_bool32 fp_producer_eof;
static ma_atomic_bool32 fp_playing;
static ma_atomic_float fp_volume = { 1.0f };

/* Publish the callback/userdata pair atomically, including its lifetime. */
static ma_atomic_spinlock fp_callback_lock;
static fp_ma_eof_callback fp_eof_callback;
static void* fp_eof_userdata;

static void fp_clear_progress(void)
{
    ma_atomic_uint64_set(&fp_total_frames, 0);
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
    ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    ma_atomic_spinlock_lock(&fp_callback_lock);
    /* Must return promptly and NEVER call any fp_ma_* function. */
    if (fp_eof_callback != NULL) {
        fp_eof_callback(fp_eof_userdata);
    }
    ma_atomic_spinlock_unlock(&fp_callback_lock);
}

static void fp_data_callback(ma_device* device, void* output, const void* input,
                             ma_uint32 frame_count)
{
    float* samples = (float*)output;
    ma_uint64 frames_read = 0;
    ma_int32 mode = ma_atomic_int32_get(&fp_mode);
    size_t i;
    float volume;
    (void)device;
    (void)input;

    if (output == NULL || frame_count == 0) {
        return;
    }
    memset(output, 0, (size_t)frame_count * FP_MA_CHANNELS * sizeof(float));

    if (mode == FP_MA_MODE_FILE) {
        ma_mutex_lock(&fp_decoder_mutex);
        if (fp_decoder_initialized && !ma_atomic_bool32_get(&fp_eof)) {
            ma_result result = ma_decoder_read_pcm_frames(&fp_decoder, samples,
                                                         frame_count, &frames_read);
            ma_atomic_uint64_fetch_add(&fp_played_frames, frames_read);
            /* Files have no transient producer underruns. Serialize EOF with seek. */
            if (result == MA_AT_END || frames_read < frame_count) {
                fp_finish();
            }
        }
        ma_mutex_unlock(&fp_decoder_mutex);
    } else if (mode == FP_MA_MODE_PCM && !ma_atomic_bool32_get(&fp_eof)) {
        if (ma_atomic_bool32_get(&fp_pcm_rebuffering)) {
            if (!ma_atomic_bool32_get(&fp_producer_eof) &&
                ma_pcm_rb_available_read(&fp_ring) < FP_MA_REBUFFER_FRAMES) {
                return; /* Output already contains silence. */
            }
            ma_atomic_bool32_set(&fp_pcm_rebuffering, MA_FALSE);
        }
        while (frames_read < frame_count) {
            ma_uint32 count = frame_count - (ma_uint32)frames_read;
            void* source = NULL;
            if (ma_pcm_rb_acquire_read(&fp_ring, &count, &source) != MA_SUCCESS || count == 0) {
                break;
            }
            memcpy(samples + (size_t)frames_read * FP_MA_CHANNELS, source,
                   (size_t)count * FP_MA_CHANNELS * sizeof(float));
            if (ma_pcm_rb_commit_read(&fp_ring, count) != MA_SUCCESS) {
                break;
            }
            frames_read += count;
        }
        /* Count real PCM only: silence inserted for underruns is not played media. */
        ma_atomic_uint64_fetch_add(&fp_played_frames, frames_read);
        if (frames_read < frame_count && !ma_atomic_bool32_get(&fp_producer_eof)) {
            ma_atomic_bool32_set(&fp_pcm_rebuffering, MA_TRUE);
        }
        /* Read EOF first so the producer's final committed write is visible. */
        if (ma_atomic_bool32_get(&fp_producer_eof) && ma_pcm_rb_available_read(&fp_ring) == 0) {
            fp_finish();
        }
    }

    volume = ma_atomic_float_get(&fp_volume);
    for (i = 0; i < (size_t)frame_count * FP_MA_CHANNELS; ++i) {
        samples[i] *= volume;
    }
}

static void fp_notification_callback(const ma_device_notification* notification)
{
    if (notification->type == ma_device_notification_type_stopped) {
        ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    }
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
    if (fp_initialized) {
        result = ma_device_stop(&fp_device);
    }
    ma_atomic_bool32_set(&fp_playing, MA_FALSE);
    return result;
}

static void fp_close_decoder_locked(void)
{
    if (fp_decoder_initialized) {
        ma_decoder_uninit(&fp_decoder);
        fp_decoder_initialized = MA_FALSE;
    }
}

#ifdef __cplusplus
extern "C" {
#endif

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

int32_t fp_ma_load_file(const char* path)
{
    ma_result result;
    ma_decoder_config config;
    ma_uint64 total_frames = 0;
    if (path == NULL || path[0] == '\0') {
        return (int32_t)MA_INVALID_ARGS;
    }

    ma_atomic_spinlock_lock(&fp_control_lock);
    result = fp_init_locked();
    if (result == MA_SUCCESS) {
        result = fp_stop_locked();
    }
    if (result == MA_SUCCESS) {
        ma_mutex_lock(&fp_decoder_mutex);
        fp_close_decoder_locked();
        ma_atomic_int32_set(&fp_mode, FP_MA_MODE_NONE);
        fp_free_ring_locked();
        fp_clear_progress();
        config = ma_decoder_config_init(ma_format_f32, FP_MA_CHANNELS, FP_MA_SAMPLE_RATE);
        result = ma_decoder_init_file(path, &config, &fp_decoder);
        if (result == MA_SUCCESS) {
            fp_decoder_initialized = MA_TRUE;
            if (ma_decoder_get_length_in_pcm_frames(&fp_decoder, &total_frames) != MA_SUCCESS) {
                total_frames = 0;
            }
            ma_atomic_uint64_set(&fp_total_frames, total_frames);
            ma_atomic_int32_set(&fp_mode, FP_MA_MODE_FILE);
        }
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
    ma_uint64 total_frames;
    /* Reject NaN/infinity and values whose conversion would overflow. */
    if (seconds != seconds || seconds < -DBL_MAX ||
        seconds >= (double)UINT64_MAX / FP_MA_SAMPLE_RATE) {
        return (int32_t)MA_INVALID_ARGS;
    }
    if (seconds < 0.0) {
        seconds = 0.0;
    }
    frame = (ma_uint64)(seconds * FP_MA_SAMPLE_RATE);
    ma_atomic_spinlock_lock(&fp_control_lock);
    if (fp_initialized && ma_atomic_int32_get(&fp_mode) == FP_MA_MODE_FILE) {
        ma_mutex_lock(&fp_decoder_mutex);
        total_frames = ma_atomic_uint64_get(&fp_total_frames);
        if (total_frames > 0 && frame > total_frames) {
            frame = total_frames;
        }
        result = ma_decoder_seek_to_pcm_frame(&fp_decoder, frame);
        if (result == MA_SUCCESS) {
            ma_atomic_uint64_set(&fp_played_frames, frame);
            ma_atomic_bool32_set(&fp_eof, MA_FALSE);
            ma_atomic_bool32_set(&fp_playing, ma_device_is_started(&fp_device));
        }
        ma_mutex_unlock(&fp_decoder_mutex);
    }
    ma_atomic_spinlock_unlock(&fp_control_lock);
    return (int32_t)result;
}

double fp_ma_get_duration(void)
{
    return ma_atomic_int32_get(&fp_mode) == FP_MA_MODE_FILE
        ? (double)ma_atomic_uint64_get(&fp_total_frames) / FP_MA_SAMPLE_RATE : 0.0;
}

double fp_ma_get_position(void)
{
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

int32_t fp_ma_is_playing(void)
{
    return (int32_t)ma_atomic_bool32_get(&fp_playing);
}

int32_t fp_ma_mode(void)
{
    return ma_atomic_int32_get(&fp_mode);
}

#ifdef __cplusplus
}
#endif
