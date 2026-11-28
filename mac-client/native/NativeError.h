#import <Foundation/Foundation.h>

// NSError descriptions follow the system language. Keep their diagnostic identifiers
// alongside the operation that failed so the message uses the app's language.
static inline NSString *ZetErrorMessage(NSString *message, NSError *error) {
    if (!error) return message;
    return [NSString stringWithFormat:@"%@ [%@ %ld]", message, error.domain, (long)error.code];
}
