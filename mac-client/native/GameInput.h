#import <AppKit/AppKit.h>

@protocol NuvGameInputSink <NSObject>
-(CGSize)inputVideoSize;
-(void)sendInputEvent:(NSDictionary *)input;
-(void)inputNotice:(NSString *)message;
@end

@interface NuvSurface : NSView
@property(nonatomic, weak) id<NuvGameInputSink> inputSink;
@property(nonatomic) BOOL granted;
-(void)installInput;
-(void)removeInput;
-(void)releaseInput;
-(void)adjustPixels;
@end

static inline CGRect NuvVideoRect(CGSize target, CGSize frame) {
    if (frame.width <= 0 || frame.height <= 0) return CGRectZero;
    double scale = fmin(target.width / frame.width, target.height / frame.height);
    double w = frame.width * scale, h = frame.height * scale;
    return CGRectMake((target.width-w)/2, (target.height-h)/2, w, h);
}
