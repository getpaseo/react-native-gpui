#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>

#include "GpuiTurboModule.h"

#include <atomic>
#include <string>

extern "C" void rn_gpui_accessibility_setting_changed(
    const char *eventName,
    bool enabled);

static id accessibilityOptionsObserver = nil;
static std::atomic<bool> accessibilityObservingStarted{false};
static std::atomic<bool> lastVoiceOver{false};
static std::atomic<bool> lastReduceMotion{false};
static std::atomic<bool> lastReduceTransparency{false};
static std::atomic<bool> lastIncreaseContrast{false};
static std::atomic<bool> lastInvertColors{false};

@interface GpuiVoiceOverObserver : NSObject
@end

@implementation GpuiVoiceOverObserver
- (void)observeValueForKeyPath:(NSString *)keyPath
                      ofObject:(id)object
                        change:(NSDictionary<NSKeyValueChangeKey, id> *)change
                       context:(void *)context
{
  if ([keyPath isEqualToString:@"voiceOverEnabled"]) {
    const bool enabled = NSWorkspace.sharedWorkspace.isVoiceOverEnabled;
    lastVoiceOver.store(enabled, std::memory_order_relaxed);
    dispatch_async(dispatch_get_main_queue(), ^{
      rn_gpui_accessibility_setting_changed("screenReaderChanged", enabled);
    });
  } else {
    [super observeValueForKeyPath:keyPath
                         ofObject:object
                           change:change
                          context:context];
  }
}
@end

static GpuiVoiceOverObserver *voiceOverObserver = nil;

extern "C" bool rn_gpui_accessibility_ready()
{
  return accessibilityObservingStarted.load(std::memory_order_acquire);
}

extern "C" bool rn_gpui_get_voice_over()
{
  if (accessibilityObservingStarted.load(std::memory_order_acquire)) {
    return lastVoiceOver.load(std::memory_order_relaxed);
  }
  if (NSThread.isMainThread) {
    return NSWorkspace.sharedWorkspace.isVoiceOverEnabled;
  }
  return false;
}

extern "C" bool rn_gpui_get_invert_colors()
{
  if (accessibilityObservingStarted.load(std::memory_order_acquire)) {
    return lastInvertColors.load(std::memory_order_relaxed);
  }
  if (NSThread.isMainThread) {
    return NSWorkspace.sharedWorkspace.accessibilityDisplayShouldInvertColors;
  }
  return false;
}

extern "C" bool rn_gpui_get_reduce_motion()
{
  if (accessibilityObservingStarted.load(std::memory_order_acquire)) {
    return lastReduceMotion.load(std::memory_order_relaxed);
  }
  if (NSThread.isMainThread) {
    return NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
  }
  return false;
}

extern "C" bool rn_gpui_get_reduce_transparency()
{
  if (accessibilityObservingStarted.load(std::memory_order_acquire)) {
    return lastReduceTransparency.load(std::memory_order_relaxed);
  }
  if (NSThread.isMainThread) {
    return NSWorkspace.sharedWorkspace
        .accessibilityDisplayShouldReduceTransparency;
  }
  return false;
}

extern "C" bool rn_gpui_get_increase_contrast()
{
  if (accessibilityObservingStarted.load(std::memory_order_acquire)) {
    return lastIncreaseContrast.load(std::memory_order_relaxed);
  }
  if (NSThread.isMainThread) {
    return NSWorkspace.sharedWorkspace
        .accessibilityDisplayShouldIncreaseContrast;
  }
  return false;
}

extern "C" void rn_gpui_start_accessibility_observing()
{
  dispatch_block_t start = ^{
    if (accessibilityOptionsObserver != nil) {
      accessibilityObservingStarted.store(true, std::memory_order_release);
      return;
    }
    NSWorkspace *workspace = NSWorkspace.sharedWorkspace;
    lastVoiceOver.store(
        workspace.isVoiceOverEnabled, std::memory_order_relaxed);
    lastReduceMotion.store(
        workspace.accessibilityDisplayShouldReduceMotion,
        std::memory_order_relaxed);
    lastReduceTransparency.store(
        workspace.accessibilityDisplayShouldReduceTransparency,
        std::memory_order_relaxed);
    lastIncreaseContrast.store(
        workspace.accessibilityDisplayShouldIncreaseContrast,
        std::memory_order_relaxed);
    lastInvertColors.store(
        workspace.accessibilityDisplayShouldInvertColors,
        std::memory_order_relaxed);
    voiceOverObserver = [GpuiVoiceOverObserver new];
    [workspace addObserver:voiceOverObserver
                forKeyPath:@"voiceOverEnabled"
                   options:NSKeyValueObservingOptionNew
                   context:nullptr];
    accessibilityOptionsObserver = [workspace.notificationCenter
        addObserverForName:
            NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification
                    object:nil
                     queue:NSOperationQueue.mainQueue
                usingBlock:^(__unused NSNotification *notification) {
                  NSWorkspace *workspace = NSWorkspace.sharedWorkspace;
                  const bool reduceMotion =
                      workspace.accessibilityDisplayShouldReduceMotion;
                  const bool reduceTransparency =
                      workspace.accessibilityDisplayShouldReduceTransparency;
                  const bool increaseContrast =
                      workspace.accessibilityDisplayShouldIncreaseContrast;
                  const bool invertColors =
                      workspace.accessibilityDisplayShouldInvertColors;
                  if (invertColors !=
                      lastInvertColors.exchange(
                          invertColors, std::memory_order_relaxed)) {
                    rn_gpui_accessibility_setting_changed(
                        "invertColorsChanged", invertColors);
                  }
                  if (reduceMotion !=
                      lastReduceMotion.exchange(
                          reduceMotion, std::memory_order_relaxed)) {
                    rn_gpui_accessibility_setting_changed(
                        "reduceMotionChanged", reduceMotion);
                  }
                  if (reduceTransparency !=
                      lastReduceTransparency.exchange(
                          reduceTransparency, std::memory_order_relaxed)) {
                    rn_gpui_accessibility_setting_changed(
                        "reduceTransparencyChanged", reduceTransparency);
                  }
                  if (increaseContrast !=
                      lastIncreaseContrast.exchange(
                          increaseContrast, std::memory_order_relaxed)) {
                    rn_gpui_accessibility_setting_changed(
                        "darkerSystemColorsChanged", increaseContrast);
                  }
                }];
    accessibilityObservingStarted.store(true, std::memory_order_release);
  };
  if (NSThread.isMainThread) {
    start();
  } else {
    dispatch_sync(dispatch_get_main_queue(), start);
  }
}

extern "C" void rn_gpui_stop_accessibility_observing()
{
  if (!accessibilityObservingStarted.exchange(
          false, std::memory_order_acq_rel)) {
    return;
  }
  dispatch_block_t stop = ^{
    if (accessibilityOptionsObserver != nil) {
      [NSWorkspace.sharedWorkspace.notificationCenter
          removeObserver:accessibilityOptionsObserver];
      accessibilityOptionsObserver = nil;
      [NSWorkspace.sharedWorkspace removeObserver:voiceOverObserver
                                       forKeyPath:@"voiceOverEnabled"];
      voiceOverObserver = nil;
    }
  };
  if (NSThread.isMainThread) {
    stop();
  } else {
    dispatch_sync(dispatch_get_main_queue(), stop);
  }
}

extern "C" void rn_gpui_announce_accessibility(
    const char *message,
    int priorityLevel)
{
  if (message == nullptr || message[0] == '\0') {
    return;
  }
  if (!accessibilityObservingStarted.load(std::memory_order_acquire)) {
    std::string deferred(message);
    rngpui::dispatchMain([deferred = std::move(deferred), priorityLevel] {
      rn_gpui_announce_accessibility(deferred.c_str(), priorityLevel);
    });
    return;
  }
  NSString *announcement = [[NSString alloc] initWithUTF8String:message];
  if (announcement == nil) {
    return;
  }
  const auto priority = priorityLevel == 2 ? NSAccessibilityPriorityHigh
      : priorityLevel == 0                 ? NSAccessibilityPriorityLow
                                           : NSAccessibilityPriorityMedium;
  NSDictionary *info = @{
    NSAccessibilityAnnouncementKey : announcement,
    NSAccessibilityPriorityKey : @(priority),
  };
  dispatch_async(dispatch_get_main_queue(), ^{
    if (NSApp != nil) {
      NSAccessibilityPostNotificationWithUserInfo(
          NSApp, NSAccessibilityAnnouncementRequestedNotification, info);
    }
  });
}
