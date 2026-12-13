// Quick Look thumbnail generator for Qdit projects. It extracts the BMP that
// the editor embeds in a .qdit container and hands it back to Quick Look.

#import <Foundation/Foundation.h>
#import <string.h>
#import <QuickLook/QuickLook.h>

static NSData *qd_embedded_bmp(NSData *data) {
    if (data.length < 32) {
        return nil;
    }
    const unsigned char *bytes = (const unsigned char *)data.bytes;
    if (memcmp(bytes, "QDITPRJ\0", 8) != 0) {
        return nil;
    }
    uint32_t flags = 0;
    uint64_t json_len = 0;
    uint64_t thumb_len = 0;
    memcpy(&flags, bytes + 12, 4);
    memcpy(&json_len, bytes + 16, 8);
    memcpy(&thumb_len, bytes + 24, 8);
    if ((flags & 2u) == 0 || thumb_len == 0) {
        return nil;
    }
    NSUInteger start = 32u + (NSUInteger)json_len;
    if (start > data.length || thumb_len > data.length - start) {
        return nil;
    }
    return [data subdataWithRange:NSMakeRange(start, (NSUInteger)thumb_len)];
}

OSStatus GenerateThumbnailForURL(void *thisInterface,
                                 QLThumbnailRequestRef thumbnail,
                                 CFURLRef url,
                                 CFStringRef contentTypeUTI,
                                 CFDictionaryRef options,
                                 CGSize maxSize) {
    @autoreleasepool {
        NSURL *nsurl = (__bridge NSURL *)url;
        NSData *data = [NSData dataWithContentsOfURL:nsurl];
        NSData *bmp = qd_embedded_bmp(data);
        if (bmp == nil) {
            return noErr;
        }
        NSString *path = [NSTemporaryDirectory()
            stringByAppendingPathComponent:[[NSUUID UUID] UUIDString]];
        path = [path stringByAppendingPathExtension:@"bmp"];
        if (![bmp writeToFile:path atomically:YES]) {
            return noErr;
        }
        CFURLRef image_url = CFURLCreateWithFileSystemPath(
            kCFAllocatorDefault,
            (__bridge CFStringRef)path,
            kCFURLPOSIXPathStyle,
            false);
        if (image_url != NULL) {
            QLThumbnailRequestSetImageAtURL(thumbnail, image_url, NULL);
            CFRelease(image_url);
        }
        [[NSFileManager defaultManager] removeItemAtPath:path error:nil];
    }
    return noErr;
}

void CancelThumbnailGeneration(void *thisInterface, QLThumbnailRequestRef thumbnail) {
}

OSStatus GeneratePreviewForURL(void *thisInterface,
                               QLPreviewRequestRef preview,
                               CFURLRef url,
                               CFStringRef contentTypeUTI,
                               CFDictionaryRef options) {
    return noErr;
}

void CancelPreviewGeneration(void *thisInterface, QLPreviewRequestRef preview) {
}
