#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <Foundation/Foundation.h>
#include <stdatomic.h>

// Single producer (HAL), single consumer (Rekk's processing thread). Never
// block Core Audio on a lock, an allocation, WebRTC or the UI.
#define CAPACITY 32768
typedef struct {
    AudioObjectID tap;
    AudioDeviceID aggregate;
    AudioDeviceIOProcID io;
    bool started;
    _Atomic uint32_t write;
    _Atomic uint32_t read;
    float samples[CAPACITY];
} RekkTap;

bool rekk_has_audio_taps(void) {
    if (@available(macOS 14.2, *)) return true;
    return false;
}

static OSStatus receiveAudio(AudioDeviceID device, const AudioTimeStamp *now,
                             const AudioBufferList *input, const AudioTimeStamp *inputTime,
                             AudioBufferList *output, const AudioTimeStamp *outputTime, void *context) {
    (void)device; (void)now; (void)inputTime; (void)output; (void)outputTime;
    RekkTap *tap = context;
    if (!input || !input->mNumberBuffers) return noErr;
    const AudioBuffer *buffer = &input->mBuffers[0];
    if (!buffer->mData || !buffer->mNumberChannels) return noErr;
    const float *data = buffer->mData;
    uint32_t count = buffer->mDataByteSize / sizeof(float) / buffer->mNumberChannels;
    uint32_t write = atomic_load_explicit(&tap->write, memory_order_relaxed);
    uint32_t read = atomic_load_explicit(&tap->read, memory_order_acquire);
    count = MIN(count, CAPACITY - (write - read));
    for (uint32_t i = 0; i < count; i++) {
        // The global mono mixdown has exactly one input channel.
        tap->samples[(write + i) % CAPACITY] = data[i * buffer->mNumberChannels];
    }
    atomic_store_explicit(&tap->write, write + count, memory_order_release);
    return noErr;
}

uint32_t rekk_tap_read(RekkTap *tap, float *out, uint32_t maxFrames) {
    uint32_t read = atomic_load_explicit(&tap->read, memory_order_relaxed);
    uint32_t write = atomic_load_explicit(&tap->write, memory_order_acquire);
    uint32_t count = MIN(maxFrames, write - read);
    for (uint32_t i = 0; i < count; i++) out[i] = tap->samples[(read + i) % CAPACITY];
    atomic_store_explicit(&tap->read, read + count, memory_order_release);
    return count;
}

OSStatus rekk_tap_stop(RekkTap *tap) {
    OSStatus status = noErr;
    if (tap->started) status = AudioDeviceStop(tap->aggregate, tap->io);
    bool stillRunning = false;
    if (tap->io) {
        OSStatus result = AudioDeviceDestroyIOProcID(tap->aggregate, tap->io);
        stillRunning = status != noErr && result != noErr;
        if (!status) status = result;
    }
    if (tap->aggregate) {
        OSStatus result = AudioHardwareDestroyAggregateDevice(tap->aggregate);
        // Keep the callback context alive if HAL rejected every stop request.
        if (stillRunning && result) return result;
        if (!status) status = result;
    }
    if (@available(macOS 14.2, *)) {
        if (tap->tap) {
            OSStatus result = AudioHardwareDestroyProcessTap(tap->tap);
            if (!status) status = result;
        }
    }
    free(tap);
    return status;
}

API_AVAILABLE(macos(14.2))
static OSStatus startTap(RekkTap *tap, double *sampleRate) {
    CATapDescription *description =
        [[CATapDescription alloc] initMonoGlobalTapButExcludeProcesses:@[]];
    description.name = @"Rekk system audio";
    description.privateTap = YES;
    description.muteBehavior = CATapUnmuted;
    description.UUID = NSUUID.UUID;
    OSStatus status = AudioHardwareCreateProcessTap(description, &tap->tap);
    if (status) return status;

    NSDictionary *config = @{
        @kAudioAggregateDeviceNameKey: description.name,
        @kAudioAggregateDeviceUIDKey: NSUUID.UUID.UUIDString,
        @kAudioAggregateDeviceIsPrivateKey: @YES,
        @kAudioAggregateDeviceTapAutoStartKey: @YES,
        @kAudioAggregateDeviceTapListKey: @[@{
            @kAudioSubTapUIDKey: description.UUID.UUIDString,
            @kAudioSubTapDriftCompensationKey: @YES,
        }],
    };
    status = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)config, &tap->aggregate);
    if (status) return status;

    AudioObjectPropertyAddress address = {
        kAudioDevicePropertyStreamFormat, kAudioObjectPropertyScopeInput, kAudioObjectPropertyElementMain
    };
    AudioStreamBasicDescription format = {};
    UInt32 size = sizeof(format);
    status = AudioObjectGetPropertyData(tap->aggregate, &address, 0, NULL, &size, &format);
    if (status) return status;
    if (format.mFormatID != kAudioFormatLinearPCM || !(format.mFormatFlags & kAudioFormatFlagIsFloat)
        || format.mBitsPerChannel != 32 || format.mChannelsPerFrame != 1 || !(format.mSampleRate >= 8000 && format.mSampleRate <= 384000))
        return kAudioHardwareUnsupportedOperationError;
    *sampleRate = format.mSampleRate;
    status = AudioDeviceCreateIOProcID(tap->aggregate, receiveAudio, tap, &tap->io);
    if (status) return status;
    status = AudioDeviceStart(tap->aggregate, tap->io);
    tap->started = status == noErr;
    return status;
}

OSStatus rekk_tap_start(RekkTap **result, double *sampleRate) {
    if (@available(macOS 14.2, *)) {
        @autoreleasepool {
            RekkTap *tap = calloc(1, sizeof(RekkTap));
            if (!tap) return kAudioHardwareUnspecifiedError;
            OSStatus status = startTap(tap, sampleRate);
            if (status) {
                rekk_tap_stop(tap);
                return status;
            }
            *result = tap;
            return noErr;
        }
    }
    return kAudioHardwareUnsupportedOperationError;
}
