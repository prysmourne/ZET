#import <ScreenCaptureKit/ScreenCaptureKit.h>

// A snapshot of a user's selected extended desktop in Quartz global points.
@interface ZetDesktopLayout : NSObject
+ (instancetype)withDisplays:(NSArray<SCDisplay *> *)displays;
@property(nonatomic, readonly) CGSize pixelSize;
@property(nonatomic, readonly) CGRect bounds;
@property(nonatomic, readonly) CGDirectDisplayID singleDisplay;
@property(nonatomic, readonly) SCContentFilter *singleFilter;
- (BOOL)isCurrent;
@end

@interface ZetDesktopLayout (Preview)
- (id)previewWidth:(unsigned)w height:(unsigned)h
             fetch:(id (^)(SCContentFilter *filter, unsigned width, unsigned height))fetch;
@end

// Sample callbacks, compositing and stop run on the supplied serial capture queue.
@interface ZetDesktopStream : NSObject <SCStreamOutput, SCStreamDelegate>
- (instancetype)initWithLayout:(ZetDesktopLayout *)layout width:(unsigned)w height:(unsigned)h
                           fps:(unsigned)fps queue:(dispatch_queue_t)queue
                         frame:(void (^)(CVPixelBufferRef image, CMTime time))frame
                       failure:(void (^)(NSString *reason))failure;
- (BOOL)start:(NSString **)reason;
- (void)scheduleFrame;
- (void)stop;
@end

#ifdef NUVION_CAPTURE_TEST
bool ZetTestDesktopComposite(void);
#endif
