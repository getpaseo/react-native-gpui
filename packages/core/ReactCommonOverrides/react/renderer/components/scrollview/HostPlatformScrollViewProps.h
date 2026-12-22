#pragma once

#include <react/renderer/components/scrollview/BaseScrollViewProps.h>
#include <react/renderer/core/PropsMacros.h>
#include <react/renderer/core/propsConversions.h>

namespace facebook::react {

class HostPlatformScrollViewProps : public BaseScrollViewProps {
 public:
  HostPlatformScrollViewProps() = default;
  HostPlatformScrollViewProps(
      const PropsParserContext& context,
      const HostPlatformScrollViewProps& sourceProps,
      const RawProps& rawProps)
      : BaseScrollViewProps(context, sourceProps, rawProps),
        pinToEnd(convertRawProp(
            context,
            rawProps,
            "pinToEnd",
            sourceProps.pinToEnd,
            false)) {}

  void setProp(
      const PropsParserContext& context,
      RawPropsPropNameHash hash,
      const char* propName,
      const RawValue& value) {
    BaseScrollViewProps::setProp(context, hash, propName, value);
    static auto defaults = HostPlatformScrollViewProps{};
    switch (hash) {
      RAW_SET_PROP_SWITCH_CASE_BASIC(pinToEnd);
    }
  }

  bool pinToEnd{false};
};

} // namespace facebook::react
