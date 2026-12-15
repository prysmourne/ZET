#pragma once

#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>

// Owned by a single interpolation worker. Inputs and output are IOSurface-backed
// NV12 buffers. The caller retains the result until Metal finishes sampling it.
@interface NuvFrameGenerator : NSObject
@property(nonatomic, readonly) size_t width, height;
@property(nonatomic, readonly) int32_t error;
-(instancetype)initWithWidth:(size_t)width height:(size_t)height;
-(id)midpointFrom:(id)previous to:(id)current ticks:(uint32_t)ticks;
@end
