#pragma once
#include <stddef.h>
#include <stdint.h>

// Interleaved signed stereo, 480 frames (10 ms) at 48 kHz. Each handle
// belongs to its opening worker. Capture reads time out after 20 ms.
void *zet_audio_capture_open(char *error, size_t size);
int zet_audio_capture_read(void *capture, int16_t *samples, char *error, size_t size);
void zet_audio_capture_close(void *capture);
void *zet_speaker_open(char *error, size_t size);
int zet_speaker_write(void *speaker, const int16_t *samples, char *error, size_t size);
void zet_speaker_close(void *speaker);
