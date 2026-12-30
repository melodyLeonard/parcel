@import AVFoundation;
@import ImageIO;
@import UniformTypeIdentifiers;
@import Vision;
#if TARGET_OS_IOS
@import UIKit;
@import PhotosUI;
#else
@import AppKit;
#endif

typedef void (*ScanReply)(void *, const char *, bool);
static NSString *const cameraError = @"Camera unavailable. Choose an image or paste the device code.";
static NSString *const imageError = @"Choose an image with one Parcel QR code or paste the device code.";

static NSString *decodeQR(VNImageRequestHandler *handler) {
    VNDetectBarcodesRequest *read = [VNDetectBarcodesRequest new];
    read.symbologies = @[VNBarcodeSymbologyQR];
    if (![handler performRequests:@[read] error:nil] || read.results.count != 1) return nil;
    NSString *text = read.results.firstObject.payloadStringValue;
    if (!text.length || text.length > 512 || [text rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].location != NSNotFound) return nil;
    return text;
}

static NSString *imageCode(NSURL *url) {
    if (!url.fileURL) return nil;
    NSNumber *size, *regular, *link;
    if (![url getResourceValue:&regular forKey:NSURLIsRegularFileKey error:nil] || !regular.boolValue ||
        ![url getResourceValue:&link forKey:NSURLIsSymbolicLinkKey error:nil] || link.boolValue ||
        ![url getResourceValue:&size forKey:NSURLFileSizeKey error:nil] || size.unsignedLongLongValue > 16 * 1024 * 1024) return nil;
    CGImageSourceRef source = CGImageSourceCreateWithURL((__bridge CFURLRef)url, NULL);
    if (!source) return nil;
    NSDictionary *metadata = CFBridgingRelease(CGImageSourceCopyPropertiesAtIndex(source, 0, NULL));
    NSUInteger width = [metadata[(__bridge NSString *)kCGImagePropertyPixelWidth] unsignedIntegerValue];
    NSUInteger height = [metadata[(__bridge NSString *)kCGImagePropertyPixelHeight] unsignedIntegerValue];
    if (width < 21 || height < 21 || width > 8192 || height > 8192 || width * height > 16000000) {
        CFRelease(source);
        return nil;
    }
    NSDictionary *options = @{
        (__bridge NSString *)kCGImageSourceCreateThumbnailFromImageAlways: @YES,
        (__bridge NSString *)kCGImageSourceCreateThumbnailWithTransform: @YES,
        (__bridge NSString *)kCGImageSourceThumbnailMaxPixelSize: @2560
    };
    CGImageRef image = CGImageSourceCreateThumbnailAtIndex(source, 0, (__bridge CFDictionaryRef)options);
    CFRelease(source);
    if (!image) return nil;
    NSString *result = decodeQR([[VNImageRequestHandler alloc] initWithCGImage:image options:@{}]);
    CGImageRelease(image);
    return result;
}

#if TARGET_OS_IOS
@interface ParcelScanner : UIViewController <AVCaptureVideoDataOutputSampleBufferDelegate, PHPickerViewControllerDelegate, UIAdaptivePresentationControllerDelegate>
@property(nonatomic, weak) UIViewController *host;
#else
@interface ParcelScanner : NSViewController <AVCaptureVideoDataOutputSampleBufferDelegate>
@property(nonatomic, weak) NSWindow *host;
#endif
@property(nonatomic) ScanReply reply;
@property(nonatomic) void *context;
@property(nonatomic, strong) AVCaptureSession *session;
@property(nonatomic, strong) AVCaptureVideoPreviewLayer *preview;
@property(nonatomic, strong) CAShapeLayer *guides;
@property(nonatomic, strong) dispatch_queue_t queue;
@property(atomic) BOOL stopped;
@property(nonatomic) CFTimeInterval lastScan;
@end

static ParcelScanner *active;

@implementation ParcelScanner

- (void)finish:(NSString *)code error:(NSString *)error {
    if (self.stopped) return;
    self.stopped = YES;
    [[NSNotificationCenter defaultCenter] removeObserver:self];
    if (self.session) {
        AVCaptureSession *session = self.session;
        dispatch_async(self.queue, ^{
            [session stopRunning];
            for (AVCaptureVideoDataOutput *output in session.outputs) [output setSampleBufferDelegate:nil queue:NULL];
        });
    }
    void (^done)(void) = ^{
        active = nil;
        self.reply(self.context, (error ?: code).UTF8String, error != nil);
    };
#if TARGET_OS_IOS
    if (self.presentingViewController) {
        [self dismissViewControllerAnimated:YES completion:done];
        return;
    }
#else
    if (self.isViewLoaded && self.view.window.sheetParent) {
        [self.view.window.sheetParent endSheet:self.view.window];
    }
#endif
    done();
}

- (void)cancel {
    [self finish:nil error:nil];
}

- (void)readImage:(NSURL *)url {
    BOOL access = [url startAccessingSecurityScopedResource];
    NSString *code = imageCode(url);
    if (access) [url stopAccessingSecurityScopedResource];
    dispatch_async(dispatch_get_main_queue(), ^{ [self finish:code error:code ? nil : imageError]; });
}

- (void)pickImage {
#if TARGET_OS_IOS
    PHPickerConfiguration *config = [PHPickerConfiguration new];
    config.selectionLimit = 1;
    config.filter = PHPickerFilter.imagesFilter;
    PHPickerViewController *panel = [[PHPickerViewController alloc] initWithConfiguration:config];
    panel.delegate = self;
    [self.host presentViewController:panel animated:YES completion:nil];
#else
    NSOpenPanel *panel = NSOpenPanel.openPanel;
    panel.allowedContentTypes = @[UTTypeImage];
    panel.canChooseDirectories = NO;
    panel.allowsMultipleSelection = NO;
    panel.prompt = @"Scan";
    [panel beginSheetModalForWindow:self.host completionHandler:^(NSModalResponse result) {
        if (result != NSModalResponseOK) { [self cancel]; return; }
        NSURL *url = panel.URL;
        dispatch_async(self.queue, ^{ [self readImage:url]; });
    }];
#endif
}

#if TARGET_OS_IOS
- (void)picker:(PHPickerViewController *)picker didFinishPicking:(NSArray<PHPickerResult *> *)results {
    [picker dismissViewControllerAnimated:YES completion:^{
        NSItemProvider *provider = results.firstObject.itemProvider;
        if (!provider) { [self cancel]; return; }
        [provider loadFileRepresentationForTypeIdentifier:UTTypeImage.identifier completionHandler:^(
            NSURL *url, __unused NSError *error) {
            [self readImage:url];
        }];
    }];
}

- (void)presentationControllerDidDismiss:(__unused UIPresentationController *)presentationController {
    [self cancel];
}

- (NSArray<UIKeyCommand *> *)keyCommands {
    return @[[UIKeyCommand keyCommandWithInput:UIKeyInputEscape modifierFlags:0 action:@selector(cancel)]];
}
#else
- (void)loadView {
    self.view = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 416, 440)];
    self.view.wantsLayer = YES;
}
#endif

- (void)viewDidLoad {
    [super viewDidLoad];
    self.view.layer.backgroundColor = CGColorGetConstantColor(kCGColorBlack);
    self.preview = [AVCaptureVideoPreviewLayer layerWithSession:self.session];
    self.preview.videoGravity = AVLayerVideoGravityResizeAspectFill;
    [self.view.layer addSublayer:self.preview];
    self.guides = [CAShapeLayer layer];
    self.guides.lineWidth = 4;
    self.guides.lineCap = kCALineCapRound;
    self.guides.lineJoin = kCALineJoinRound;
    self.guides.fillColor = nil;
    self.guides.strokeColor = CGColorGetConstantColor(kCGColorWhite);
    [self.view.layer addSublayer:self.guides];
#if TARGET_OS_IOS
    UILabel *title = [UILabel new];
    title.font = [UIFont boldSystemFontOfSize:20];
    title.textColor = UIColor.whiteColor;
    title.text = @"Scan Parcel code";
    UIButton *close = [UIButton buttonWithType:UIButtonTypeSystem];
    [close setImage:[UIImage systemImageNamed:@"xmark"] forState:UIControlStateNormal];
    close.tintColor = UIColor.whiteColor;
    close.accessibilityLabel = @"Cancel";
    [close addTarget:self action:@selector(cancel) forControlEvents:UIControlEventTouchUpInside];
    NSLayoutYAxisAnchor *top = self.view.safeAreaLayoutGuide.topAnchor;
#else
    NSTextField *title = [NSTextField labelWithString:@"Scan Parcel code"];
    title.font = [NSFont boldSystemFontOfSize:20];
    title.textColor = NSColor.whiteColor;
    NSImage *icon = [NSImage imageWithSystemSymbolName:@"xmark" accessibilityDescription:@"Cancel"];
    NSButton *close = [NSButton buttonWithImage:icon target:self action:@selector(cancel)];
    close.bordered = NO;
    close.contentTintColor = NSColor.whiteColor;
    close.keyEquivalent = @"\033";
    close.accessibilityLabel = @"Cancel";
    NSLayoutYAxisAnchor *top = self.view.topAnchor;
#endif
    close.translatesAutoresizingMaskIntoConstraints = NO;
    title.translatesAutoresizingMaskIntoConstraints = NO;
    [self.view addSubview:title];
    [self.view addSubview:close];
    [NSLayoutConstraint activateConstraints:@[
        [close.widthAnchor constraintEqualToConstant:44],
        [close.heightAnchor constraintEqualToConstant:44],
        [close.topAnchor constraintEqualToAnchor:top constant:8],
        [close.trailingAnchor constraintEqualToAnchor:self.view.trailingAnchor constant:-8],
        [title.leadingAnchor constraintEqualToAnchor:self.view.leadingAnchor constant:20],
        [title.centerYAnchor constraintEqualToAnchor:close.centerYAnchor]
    ]];
}

#if TARGET_OS_IOS
- (void)viewDidLayoutSubviews {
    [super viewDidLayoutSubviews];
    CGFloat header = self.view.safeAreaInsets.top + 60;
    UIInterfaceOrientation orientation;
    if (@available(iOS 26, *)) orientation = self.view.window.windowScene.effectiveGeometry.interfaceOrientation;
#if __IPHONE_OS_VERSION_MIN_REQUIRED < 260000
    else orientation = self.view.window.windowScene.interfaceOrientation;
#endif
    AVCaptureConnection *connection = self.preview.connection;
    if (@available(iOS 17, *)) {
        CGFloat angle = orientation == UIInterfaceOrientationLandscapeRight ? 0 :
            orientation == UIInterfaceOrientationLandscapeLeft ? 180 :
            orientation == UIInterfaceOrientationPortraitUpsideDown ? 270 : 90;
        if ([connection isVideoRotationAngleSupported:angle]) connection.videoRotationAngle = angle;
    }
#if __IPHONE_OS_VERSION_MIN_REQUIRED < 170000
    else if (orientation && connection.isVideoOrientationSupported) {
        connection.videoOrientation = (AVCaptureVideoOrientation)orientation;
    }
#endif
    CGFloat y = header;
#else
- (void)viewDidLayout {
    [super viewDidLayout];
    CGFloat header = 60, y = 0;
#endif
    CGFloat width = self.view.bounds.size.width, height = MAX(0, self.view.bounds.size.height - header);
    CGRect frame = CGRectMake(0, y, width, height);
    CGFloat radius = MAX(0, MIN(width, height) / 2 - 30);
    CGMutablePathRef path = CGPathCreateMutable();
    for (NSInteger a = -1; a <= 1; a += 2) {
        for (NSInteger b = -1; b <= 1; b += 2) {
            CGFloat x = width / 2 + a * radius, z = height / 2 + b * radius;
            CGPathMoveToPoint(path, NULL, x - 26 * a, z);
            CGPathAddLineToPoint(path, NULL, x, z);
            CGPathAddLineToPoint(path, NULL, x, z - 26 * b);
        }
    }
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    self.preview.frame = frame;
    self.guides.frame = frame;
    self.guides.path = path;
    [CATransaction commit];
    CGPathRelease(path);
}

- (void)captureOutput:(__unused AVCaptureOutput *)output didOutputSampleBuffer:(CMSampleBufferRef)sample
       fromConnection:(__unused AVCaptureConnection *)connection {
    CFTimeInterval now = CACurrentMediaTime();
    if (self.stopped || now - self.lastScan < 0.2) return;
    self.lastScan = now;
    @autoreleasepool {
        NSString *code = decodeQR([[VNImageRequestHandler alloc] initWithCMSampleBuffer:sample options:@{}]);
        if (code) dispatch_async(dispatch_get_main_queue(), ^{ [self finish:code error:nil]; });
    }
}

- (void)interrupted:(__unused NSNotification *)notification {
    dispatch_async(dispatch_get_main_queue(), ^{ [self finish:nil error:cameraError]; });
}

- (void)showCamera:(AVCaptureSession *)session {
    if (self.stopped) return;
    if (!session || !self.host) { [self finish:nil error:cameraError]; return; }
    self.session = session;
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    [center addObserver:self selector:@selector(interrupted:) name:AVCaptureSessionRuntimeErrorNotification object:session];
    [center addObserver:self selector:@selector(interrupted:) name:AVCaptureSessionWasInterruptedNotification object:session];
#if TARGET_OS_IOS
    if (!self.host.view.window || self.host.presentedViewController ||
        UIApplication.sharedApplication.applicationState == UIApplicationStateBackground) { [self cancel]; return; }
    self.overrideUserInterfaceStyle = UIUserInterfaceStyleDark;
    self.modalPresentationStyle = UIModalPresentationFormSheet;
    self.preferredContentSize = CGSizeMake(416, 440);
    self.presentationController.delegate = self;
    [center addObserver:self selector:@selector(interrupted:) name:UIApplicationDidEnterBackgroundNotification object:nil];
    [self.host presentViewController:self animated:YES completion:nil];
#else
    if (!self.host.visible || self.host.attachedSheet) { [self cancel]; return; }
    NSWindow *panel = [NSWindow windowWithContentViewController:self];
    panel.styleMask = NSWindowStyleMaskTitled | NSWindowStyleMaskFullSizeContentView;
    panel.titleVisibility = NSWindowTitleHidden;
    panel.titlebarAppearsTransparent = YES;
    panel.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
    [center addObserver:self selector:@selector(interrupted:) name:NSWindowWillCloseNotification object:self.host];
    [center addObserver:self selector:@selector(interrupted:) name:NSApplicationDidResignActiveNotification object:nil];
    [self.host beginSheet:panel completionHandler:^(__unused NSModalResponse result) { [self cancel]; }];
#endif
    dispatch_async(self.queue, ^{
        if (!self.stopped) [session startRunning];
        if (!session.running) [self interrupted:nil];
    });
    __weak ParcelScanner *scanner = self;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 90 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        [scanner finish:nil error:@"Scanner timed out. Scan again or paste the device code."];
    });
}

- (AVCaptureSession *)cameraSession {
#if TARGET_OS_IOS
    AVCaptureDevice *camera = [AVCaptureDevice defaultDeviceWithDeviceType:AVCaptureDeviceTypeBuiltInWideAngleCamera
        mediaType:AVMediaTypeVideo position:AVCaptureDevicePositionBack];
#else
    AVCaptureDevice *camera = [AVCaptureDevice defaultDeviceWithMediaType:AVMediaTypeVideo];
#endif
    if (!camera) return nil;
    AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:camera error:nil];
    AVCaptureSession *session = [AVCaptureSession new];
    if (!input || ![session canAddInput:input]) return nil;
    [session addInput:input];
    if ([session canSetSessionPreset:AVCaptureSessionPreset1280x720]) session.sessionPreset = AVCaptureSessionPreset1280x720;
    AVCaptureVideoDataOutput *output = [AVCaptureVideoDataOutput new];
    if (![session canAddOutput:output]) return nil;
    output.alwaysDiscardsLateVideoFrames = YES;
    [output setSampleBufferDelegate:self queue:self.queue];
    [session addOutput:output];
    return session;
}

- (void)scan {
    if (![NSBundle.mainBundle objectForInfoDictionaryKey:@"NSCameraUsageDescription"]) {
        [self finish:nil error:cameraError];
        return;
    }
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL granted) {
        dispatch_async(self.queue, ^{
            AVCaptureSession *session = granted ? [self cameraSession] : nil;
            dispatch_async(dispatch_get_main_queue(), ^{ [self showCamera:session]; });
        });
    }];
}
@end

void parcel_scan_invite(void *view, bool image, ScanReply reply, void *context) {
#if TARGET_OS_IOS
    UIViewController *host = (__bridge UIViewController *)view;
    bool available = host.view.window && !host.presentedViewController;
#else
    NSWindow *host = ((__bridge NSView *)view).window;
    bool available = host && !host.attachedSheet;
#endif
    if (active || !available) {
        reply(context, "Close the current sheet and try again.", true);
        return;
    }
    active = [ParcelScanner new];
    active.host = host;
    active.context = context;
    active.reply = reply;
    active.queue = dispatch_queue_create("dev.parcel.qr", DISPATCH_QUEUE_SERIAL);
    if (image) [active pickImage];
    else [active scan];
}
