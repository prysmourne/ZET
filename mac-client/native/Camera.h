#import <AVFoundation/AVFoundation.h>

// Only video devices are enumerated. Selecting a device is the camera-permission boundary.
NSArray<NSDictionary *> *ZetVideoDevices(void);

typedef void (^ZetCameraSample)(CMSampleBufferRef sample);
typedef void (^ZetCameraFailure)(NSString *reason);

@interface ZetCamera : NSObject
+ (instancetype)selectDevice:(NSString *)identity error:(NSString **)reason;
@property(nonatomic, readonly) CMVideoDimensions dimensions;
@property(nonatomic, readonly) dispatch_queue_t frameQueue;
// Called from workers outside frameQueue. The encoder and one-shot previews share one session.
- (id)attachWidth:(unsigned)width height:(unsigned)height fps:(unsigned)fps
           sample:(ZetCameraSample)sample failure:(ZetCameraFailure)failure error:(NSString **)reason;
- (void)detach:(id)tap;
- (id)previewWithWidth:(unsigned)width height:(unsigned)height;
@end
#ifdef NUVION_CAPTURE_TEST
ZetCamera *ZetCameraFixture(void);
#endif
