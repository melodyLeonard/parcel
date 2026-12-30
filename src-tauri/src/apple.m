@import AVFoundation;
@import ImageIO;
@import QuickLookThumbnailing;
@import UniformTypeIdentifiers;

static const CGFloat edge = 256;

static NSData *png(CGImageRef image) {
    if (!image || CGImageGetWidth(image) > edge || CGImageGetHeight(image) > edge) return nil;
    NSMutableData *data = [NSMutableData data];
    CGImageDestinationRef writer = CGImageDestinationCreateWithData(
        (__bridge CFMutableDataRef)data, (__bridge CFStringRef)UTTypePNG.identifier, 1, NULL);
    if (!writer) return nil;
    CGImageDestinationAddImage(writer, image, NULL);
    BOOL ok = CGImageDestinationFinalize(writer);
    CFRelease(writer);
    return ok ? data : nil;
}

static NSData *downsample(CGImageSourceRef source) {
    if (!source) return nil;
    NSDictionary *options = @{
        (__bridge NSString *)kCGImageSourceCreateThumbnailFromImageAlways: @YES,
        (__bridge NSString *)kCGImageSourceCreateThumbnailWithTransform: @YES,
        (__bridge NSString *)kCGImageSourceThumbnailMaxPixelSize: @(edge)
    };
    CGImageRef image = CGImageSourceCreateThumbnailAtIndex(source, 0, (__bridge CFDictionaryRef)options);
    CFRelease(source);
    NSData *data = png(image);
    if (image) CGImageRelease(image);
    return data;
}

static NSData *mediaThumbnail(NSURL *url, BOOL audio) {
    AVURLAsset *asset = [AVURLAsset URLAssetWithURL:url options:@{
        AVURLAssetReferenceRestrictionsKey: @(AVAssetReferenceRestrictionForbidAll)
    }];
    if (audio) {
        NSArray *covers = [AVMetadataItem metadataItemsFromArray:asset.commonMetadata
                                            filteredByIdentifier:AVMetadataCommonIdentifierArtwork];
        for (AVMetadataItem *cover in covers) {
            NSData *bytes = cover.dataValue;
            if (!bytes.length || bytes.length > 16 * 1024 * 1024) continue;
            NSData *result = downsample(CGImageSourceCreateWithData((__bridge CFDataRef)bytes, NULL));
            if (result) return result;
        }
        return nil;
    }

    AVAssetImageGenerator *frames = [AVAssetImageGenerator assetImageGeneratorWithAsset:asset];
    frames.appliesPreferredTrackTransform = YES;
    frames.maximumSize = CGSizeMake(edge, edge);
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block NSData *result;
    [frames generateCGImagesAsynchronouslyForTimes:@[[NSValue valueWithCMTime:CMTimeMake(1, 2)]]
         completionHandler:^(__unused CMTime requested, CGImageRef image, __unused CMTime actual,
                             __unused AVAssetImageGeneratorResult status, __unused NSError *error) {
        result = png(image);
        dispatch_semaphore_signal(ready);
    }];
    if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC))) {
        [frames cancelAllCGImageGeneration];
        return nil;
    }
    return result;
}

static NSData *quickLookThumbnail(NSURL *url) {
    QLThumbnailGenerationRequest *request = [[QLThumbnailGenerationRequest alloc]
        initWithFileAtURL:url size:CGSizeMake(edge, edge) scale:1
        representationTypes:QLThumbnailGenerationRequestRepresentationTypeThumbnail];
    QLThumbnailGenerator *generator = QLThumbnailGenerator.sharedGenerator;
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block NSData *result;
    [generator generateBestRepresentationForRequest:request completionHandler:^(
        QLThumbnailRepresentation *thumbnail, __unused NSError *error) {
        result = png(thumbnail.CGImage);
        dispatch_semaphore_signal(ready);
    }];
    if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC))) {
        [generator cancelRequest:request];
        return nil;
    }
    return result;
}

size_t parcel_thumbnail(const char *path, unsigned char *out, size_t capacity) {
    @autoreleasepool {
        NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
        UTType *type = [UTType typeWithFilenameExtension:url.pathExtension];
        NSData *result = nil;
        if ([type conformsToType:UTTypeImage]) {
            result = downsample(CGImageSourceCreateWithURL((__bridge CFURLRef)url, NULL));
        } else if ([type conformsToType:UTTypeAudio] || [type conformsToType:UTTypeMovie]) {
            result = mediaThumbnail(url, [type conformsToType:UTTypeAudio]);
        }
        if (!result) result = quickLookThumbnail(url);
        if (!result.length || result.length > capacity) return 0;
        [result getBytes:out length:result.length];
        return result.length;
    }
}

#if TARGET_OS_IOS
@import QuickLook;
@import UIKit;
@import ObjectiveC;

@interface ParcelPreview : NSObject <QLPreviewControllerDataSource>
@property(nonatomic, strong) NSURL *url;
@end

@implementation ParcelPreview
- (NSInteger)numberOfPreviewItemsInPreviewController:(QLPreviewController *)controller {
    return 1;
}
- (id<QLPreviewItem>)previewController:(QLPreviewController *)controller previewItemAtIndex:(NSInteger)index {
    return self.url;
}
@end

bool parcel_open(void *controller, const char *path, bool shareOnly) {
    UIViewController *host = (__bridge UIViewController *)controller;
    if (!host.view.window || host.presentedViewController) return false;
    NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
    if (!shareOnly && [QLPreviewController canPreviewItem:url]) {
        QLPreviewController *preview = [QLPreviewController new];
        ParcelPreview *source = [ParcelPreview new];
        source.url = url;
        preview.dataSource = source;
        objc_setAssociatedObject(preview, @selector(dataSource), source, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
        [host presentViewController:preview animated:YES completion:nil];
    } else {
        UIActivityViewController *share = [[UIActivityViewController alloc]
            initWithActivityItems:@[url] applicationActivities:nil];
        UIPopoverPresentationController *popover = share.popoverPresentationController;
        popover.sourceView = host.view;
        popover.sourceRect = CGRectMake(CGRectGetMidX(host.view.bounds), CGRectGetMidY(host.view.bounds), 1, 1);
        popover.permittedArrowDirections = 0;
        [host presentViewController:share animated:YES completion:nil];
    }
    return true;
}

static NSString *const bookmarkKey = @"ParcelDownloadDirectory";
static NSMutableSet<NSURL *> *grants;

static BOOL grantFolder(NSURL *url, BOOL save) {
    if (!url.isFileURL) return NO;
    BOOL opened = ![grants containsObject:url] && [url startAccessingSecurityScopedResource];
    NSFileManager *files = NSFileManager.defaultManager;
    BOOL directory = NO;
    BOOL valid = [files fileExistsAtPath:url.path isDirectory:&directory] && directory &&
        [files isWritableFileAtPath:url.path];
    if (valid && save) {
        NSData *bookmark = [url bookmarkDataWithOptions:NSURLBookmarkCreationMinimalBookmark
            includingResourceValuesForKeys:nil relativeToURL:nil error:nil];
        if (bookmark) [NSUserDefaults.standardUserDefaults setObject:bookmark forKey:bookmarkKey];
        else valid = NO;
    }
    if (opened) {
        if (valid) {
            if (!grants) grants = [NSMutableSet set];
            [grants addObject:url];
        } else {
            [url stopAccessingSecurityScopedResource];
        }
    }
    return valid;
}

bool parcel_saved_folder(char *path, size_t capacity) {
    @autoreleasepool {
        NSData *bookmark = [NSUserDefaults.standardUserDefaults dataForKey:bookmarkKey];
        if (!bookmark) return false;
        BOOL stale = NO;
        NSURL *url = [NSURL URLByResolvingBookmarkData:bookmark options:
            NSURLBookmarkResolutionWithoutUI | NSURLBookmarkResolutionWithoutImplicitStartAccessing
            relativeToURL:nil bookmarkDataIsStale:&stale error:nil];
        return grantFolder(url, stale) && [url getFileSystemRepresentation:path maxLength:capacity];
    }
}

typedef void (*FolderReply)(void *, const char *, bool, void *);
typedef NS_ENUM(int, ParcelPickerAction) {
    ParcelDestination, ParcelExport, ParcelMove, ParcelSendDirectory
};

void parcel_release_access(void *access) {
    if (!access) return;
    NSURL *url = (__bridge_transfer NSURL *)access;
    [url stopAccessingSecurityScopedResource];
}

@interface ParcelFolderPicker : NSObject <UIDocumentPickerDelegate, UIAdaptivePresentationControllerDelegate>
@property(nonatomic) FolderReply reply;
@property(nonatomic) ParcelPickerAction action;
@property(nonatomic) void *context;
@end

@implementation ParcelFolderPicker
- (void)dealloc {
    if (_reply) _reply(_context, NULL, true, NULL);
}
- (void)finish:(NSURL *)url {
    if (!self.reply) return;
    FolderReply reply = self.reply;
    self.reply = NULL;
    void *access = NULL;
    BOOL ok = !url || url.isFileURL;
    if (ok && url && self.action == ParcelDestination) ok = grantFolder(url, YES);
    if (ok && url && (self.action == ParcelMove || self.action == ParcelSendDirectory) &&
        [url startAccessingSecurityScopedResource]) {
        access = (__bridge_retained void *)url;
    }
    reply(self.context, url.fileSystemRepresentation, ok, access);
}
- (void)documentPicker:(UIDocumentPickerViewController *)picker didPickDocumentsAtURLs:(NSArray<NSURL *> *)urls {
    [self finish:urls.firstObject];
}
- (void)documentPickerWasCancelled:(UIDocumentPickerViewController *)picker {
    [self finish:nil];
}
- (void)presentationControllerDidDismiss:(UIPresentationController *)controller {
    [self finish:nil];
}
@end

void parcel_pick(void *controller, ParcelPickerAction action, const char *sourcePath, FolderReply reply, void *context) {
    UIViewController *host = (__bridge UIViewController *)controller;
    if (!host.view.window || host.presentedViewController) {
        reply(context, NULL, false, NULL);
        return;
    }
    UIDocumentPickerViewController *picker;
    if (action == ParcelExport) {
        NSURL *file = [NSURL fileURLWithFileSystemRepresentation:sourcePath isDirectory:NO relativeToURL:nil];
        picker = [[UIDocumentPickerViewController alloc] initForExportingURLs:@[file] asCopy:YES];
    } else {
        picker = [[UIDocumentPickerViewController alloc] initForOpeningContentTypes:@[UTTypeFolder] asCopy:NO];
    }
    ParcelFolderPicker *source = [ParcelFolderPicker new];
    source.action = action;
    source.reply = reply;
    source.context = context;
    picker.delegate = source;
    picker.presentationController.delegate = source;
    objc_setAssociatedObject(picker, @selector(delegate), source, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    [host presentViewController:picker animated:YES completion:nil];
}
#endif

#if TARGET_OS_IOS
@import Security;
void parcel_share_publish(const char *dir, const char *label, const char *identifier) {
    @autoreleasepool {
        NSString *group = [[NSBundle mainBundle] objectForInfoDictionaryKey:@"ParcelKeychainGroup"];
        if (!group.length) return;
        NSString *file = [@(dir) stringByAppendingPathComponent:@"devices"];
        NSData *devices = [NSData dataWithContentsOfFile:file] ?: [NSData data];
        NSDictionary *book = @{@"devices":devices, @"name":@(label), @"id":@(identifier)};
        NSData *data = [NSPropertyListSerialization dataWithPropertyList:book
            format:NSPropertyListBinaryFormat_v1_0 options:0 error:nil];
        if (!data) return;
        NSMutableDictionary *key = [@{
            (__bridge id)kSecClass:(__bridge id)kSecClassGenericPassword,
            (__bridge id)kSecAttrService:@"dev.parcel.transfer.peers",
            (__bridge id)kSecAttrAccount:@"share",
            (__bridge id)kSecAttrAccessGroup:group
        } mutableCopy];
        NSDictionary *values = @{(__bridge id)kSecValueData:data,
            (__bridge id)kSecAttrAccessible:(__bridge id)kSecAttrAccessibleWhenUnlockedThisDeviceOnly};
        if (SecItemUpdate((__bridge CFDictionaryRef)key, (__bridge CFDictionaryRef)values) == errSecItemNotFound) {
            [key addEntriesFromDictionary:values];
            SecItemAdd((__bridge CFDictionaryRef)key, NULL);
        }
    }
}
#endif

#if TARGET_OS_OSX
@import AppKit;
@import ObjectiveC;

typedef void (*ItemReply)(void *, const char *, bool);

void parcel_mac_pick_item(void *view, const char *peer, ItemReply reply, void *context) {
    NSWindow *window = ((__bridge NSView *)view).window;
    if (!window || window.attachedSheet) {
        reply(context, NULL, false);
        return;
    }
    NSOpenPanel *panel = [NSOpenPanel openPanel];
    panel.canChooseFiles = YES;
    panel.canChooseDirectories = YES;
    panel.allowsMultipleSelection = NO;
    panel.canCreateDirectories = NO;
    panel.prompt = @"Send";
    panel.message = [NSString stringWithFormat:@"Send a file or folder to %@. Folders are sent as ZIP files.", @(peer)];
    [panel beginSheetModalForWindow:window completionHandler:^(NSModalResponse response) {
        NSURL *url = response == NSModalResponseOK ? panel.URL : nil;
        reply(context, url.fileSystemRepresentation, response != NSModalResponseOK || url.isFileURL);
    }];
}

bool parcel_mac_share(void *view, const char *path) {
    NSView *host = (__bridge NSView *)view;
    if (!host.window) return false;
    NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
    NSSharingServicePicker *picker = [[NSSharingServicePicker alloc] initWithItems:@[url]];
    NSPoint origin = [host convertPoint:host.window.mouseLocationOutsideOfEventStream fromView:nil];
    if (!NSPointInRect(origin, host.bounds)) origin = NSMakePoint(NSMidX(host.bounds), NSMidY(host.bounds));
    static char parcelPicker;
    objc_setAssociatedObject(host, &parcelPicker, picker, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    [picker showRelativeToRect:NSMakeRect(origin.x, origin.y, 1, 1) ofView:host preferredEdge:NSMaxYEdge];
    return true;
}
#endif
