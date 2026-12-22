//! Regression tests for Yoga's `computedFlexBasis` across `MaxContent` -> `StretchFit`
//! passes (e.g., `position: absolute` with `maxHeight` and `height: auto` wrapping
//! nested `flex: 1` + `ScrollView` children).

use rn_gpui_sys as _;
use std::ffi::c_int;

#[repr(C)]
struct YGNode {
    _private: [u8; 0],
}

#[repr(C)]
struct YGConfig {
    _private: [u8; 0],
}

type YGNodeRef = *mut YGNode;
type YGNodeConstRef = *const YGNode;
type YGConfigRef = *mut YGConfig;
type YGConfigConstRef = *const YGConfig;

const YG_DIRECTION_LTR: c_int = 1;
const YG_EDGE_ALL: c_int = 8;
const YG_OVERFLOW_HIDDEN: c_int = 1;
const YG_OVERFLOW_SCROLL: c_int = 2;
const YG_POSITION_TYPE_ABSOLUTE: c_int = 2;
const YG_ERRATA_MIN_SIZE_UNDEFINED_INSTEAD_OF_AUTO: c_int = 8;
const YG_ERRATA_ALL: c_int = 2_147_483_647;
const YG_EXPERIMENTAL_FEATURE_FIX_FLEX_BASIS_FIT_CONTENT: c_int = 1;

unsafe extern "C" {
    fn YGConfigNew() -> YGConfigRef;
    fn YGConfigFree(config: YGConfigRef);
    fn YGConfigSetUseWebDefaults(config: YGConfigRef, enabled: bool);
    fn YGConfigSetErrata(config: YGConfigRef, errata: c_int);
    fn YGConfigSetExperimentalFeatureEnabled(config: YGConfigRef, feature: c_int, enabled: bool);

    fn YGNodeNewWithConfig(config: YGConfigConstRef) -> YGNodeRef;
    fn YGNodeFreeRecursive(node: YGNodeRef);
    fn YGNodeInsertChild(node: YGNodeRef, child: YGNodeRef, index: usize);
    fn YGNodeCalculateLayout(
        node: YGNodeRef,
        available_width: f32,
        available_height: f32,
        owner_direction: c_int,
    );

    fn YGNodeStyleSetPositionType(node: YGNodeRef, position_type: c_int);
    fn YGNodeStyleSetOverflow(node: YGNodeRef, overflow: c_int);
    fn YGNodeStyleSetFlex(node: YGNodeRef, flex: f32);
    fn YGNodeStyleSetFlexGrow(node: YGNodeRef, flex_grow: f32);
    fn YGNodeStyleSetFlexShrink(node: YGNodeRef, flex_shrink: f32);
    fn YGNodeStyleSetFlexBasis(node: YGNodeRef, flex_basis: f32);
    fn YGNodeStyleSetFlexBasisPercent(node: YGNodeRef, flex_basis: f32);
    fn YGNodeStyleSetFlexBasisAuto(node: YGNodeRef);
    fn YGNodeStyleSetBorder(node: YGNodeRef, edge: c_int, border: f32);
    fn YGNodeStyleSetWidth(node: YGNodeRef, width: f32);
    fn YGNodeStyleSetHeight(node: YGNodeRef, height: f32);
    fn YGNodeStyleSetMinHeight(node: YGNodeRef, min_height: f32);
    fn YGNodeStyleSetMaxHeight(node: YGNodeRef, max_height: f32);

    fn YGNodeLayoutGetTop(node: YGNodeConstRef) -> f32;
    fn YGNodeLayoutGetHeight(node: YGNodeConstRef) -> f32;
}

struct ConfigGuard(YGConfigRef);

impl ConfigGuard {
    fn new(errata: c_int, fix_flex_basis_fit_content: bool) -> Self {
        unsafe {
            let config = YGConfigNew();
            assert!(!config.is_null());
            YGConfigSetUseWebDefaults(config, false);
            YGConfigSetErrata(config, errata);
            YGConfigSetExperimentalFeatureEnabled(
                config,
                YG_EXPERIMENTAL_FEATURE_FIX_FLEX_BASIS_FIT_CONTENT,
                fix_flex_basis_fit_content,
            );
            Self(config)
        }
    }

    fn as_ptr(&self) -> YGConfigConstRef {
        self.0
    }
}

impl Drop for ConfigGuard {
    fn drop(&mut self) {
        unsafe {
            YGConfigFree(self.0);
        }
    }
}

struct TreeGuard(YGNodeRef);

impl Drop for TreeGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                YGNodeFreeRecursive(self.0);
            }
        }
    }
}

struct PopoverDetailTree {
    _root_guard: TreeGuard,
    root: YGNodeRef,
    popover: YGNodeRef,
    popover_view: YGNodeRef,
    header: YGNodeRef,
    detail: YGNodeRef,
    scroll_view: YGNodeRef,
    content: YGNodeRef,
    footer: YGNodeRef,
}

fn build_popover_detail(config: YGConfigConstRef, content_height: f32) -> PopoverDetailTree {
    unsafe {
        let root = YGNodeNewWithConfig(config);
        YGNodeStyleSetWidth(root, 800.0);
        YGNodeStyleSetHeight(root, 600.0);

        let popover = YGNodeNewWithConfig(config);
        YGNodeStyleSetPositionType(popover, YG_POSITION_TYPE_ABSOLUTE);
        YGNodeStyleSetWidth(popover, 320.0);
        YGNodeStyleSetMaxHeight(popover, 440.0);
        YGNodeStyleSetBorder(popover, YG_EDGE_ALL, 1.0);
        YGNodeStyleSetOverflow(popover, YG_OVERFLOW_HIDDEN);

        let measured = YGNodeNewWithConfig(config);
        YGNodeStyleSetFlexGrow(measured, 1.0);
        YGNodeStyleSetFlexShrink(measured, 1.0);
        YGNodeStyleSetMinHeight(measured, 0.0);

        let menu_page = YGNodeNewWithConfig(config);
        YGNodeStyleSetFlexGrow(menu_page, 1.0);
        YGNodeStyleSetFlexShrink(menu_page, 1.0);
        YGNodeStyleSetMinHeight(menu_page, 0.0);

        let popover_view = YGNodeNewWithConfig(config);
        YGNodeStyleSetFlex(popover_view, 1.0);
        YGNodeStyleSetMinHeight(popover_view, 0.0);

        let header = YGNodeNewWithConfig(config);
        YGNodeStyleSetHeight(header, 44.0);

        let detail = YGNodeNewWithConfig(config);
        YGNodeStyleSetFlex(detail, 1.0);
        YGNodeStyleSetMinHeight(detail, 0.0);

        let scroll_view = YGNodeNewWithConfig(config);
        YGNodeStyleSetFlex(scroll_view, 1.0);
        YGNodeStyleSetMinHeight(scroll_view, 0.0);
        YGNodeStyleSetOverflow(scroll_view, YG_OVERFLOW_SCROLL);

        let content = YGNodeNewWithConfig(config);
        YGNodeStyleSetHeight(content, content_height);

        let footer = YGNodeNewWithConfig(config);
        YGNodeStyleSetHeight(footer, 68.0);

        YGNodeInsertChild(scroll_view, content, 0);
        YGNodeInsertChild(detail, scroll_view, 0);
        YGNodeInsertChild(detail, footer, 1);
        YGNodeInsertChild(popover_view, header, 0);
        YGNodeInsertChild(popover_view, detail, 1);
        YGNodeInsertChild(menu_page, popover_view, 0);
        YGNodeInsertChild(measured, menu_page, 0);
        YGNodeInsertChild(popover, measured, 0);
        YGNodeInsertChild(root, popover, 0);

        PopoverDetailTree {
            _root_guard: TreeGuard(root),
            root,
            popover,
            popover_view,
            header,
            detail,
            scroll_view,
            content,
            footer,
        }
    }
}

fn layout(root: YGNodeRef) {
    unsafe {
        YGNodeCalculateLayout(root, 800.0, 600.0, YG_DIRECTION_LTR);
    }
}

fn h(node: YGNodeConstRef) -> f32 {
    unsafe { YGNodeLayoutGetHeight(node) }
}

fn top(node: YGNodeConstRef) -> f32 {
    unsafe { YGNodeLayoutGetTop(node) }
}

#[test]
fn abs_max_height_tall_detail_constrains_nested_flex1_and_scrollview() {
    for (errata, fix_fit_content) in [
        (YG_ERRATA_ALL, false),
        (YG_ERRATA_ALL, true),
        (YG_ERRATA_MIN_SIZE_UNDEFINED_INSTEAD_OF_AUTO, false),
        (YG_ERRATA_MIN_SIZE_UNDEFINED_INSTEAD_OF_AUTO, true),
    ] {
        let config = ConfigGuard::new(errata, fix_fit_content);
        let tree = build_popover_detail(config.as_ptr(), 700.0);
        layout(tree.root);

        assert_eq!(
            h(tree.popover),
            440.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.popover_view),
            438.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.header),
            44.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.detail),
            394.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.scroll_view),
            326.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.content),
            700.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            top(tree.footer),
            326.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.footer),
            68.0,
            "errata={errata} fix={fix_fit_content}"
        );
    }
}

#[test]
fn abs_max_height_short_detail_shrinks_to_content() {
    for (errata, fix_fit_content) in [
        (YG_ERRATA_ALL, false),
        (YG_ERRATA_ALL, true),
        (YG_ERRATA_MIN_SIZE_UNDEFINED_INSTEAD_OF_AUTO, false),
        (YG_ERRATA_MIN_SIZE_UNDEFINED_INSTEAD_OF_AUTO, true),
    ] {
        let config = ConfigGuard::new(errata, fix_fit_content);
        // 44 (header) + 120 (scroll content) + 68 (footer) = 232, + 2 border = 234.
        let tree = build_popover_detail(config.as_ptr(), 120.0);
        layout(tree.root);

        assert_eq!(
            h(tree.popover),
            234.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.popover_view),
            232.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.detail),
            188.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.scroll_view),
            120.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.content),
            120.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            top(tree.footer),
            120.0,
            "errata={errata} fix={fix_fit_content}"
        );
        assert_eq!(
            h(tree.footer),
            68.0,
            "errata={errata} fix={fix_fit_content}"
        );
    }
}

#[test]
fn abs_max_height_tall_and_short_list() {
    let config = ConfigGuard::new(YG_ERRATA_ALL, false);

    for (content_height, expected_popover, expected_scroll) in
        [(700.0, 440.0, 438.0), (160.0, 162.0, 160.0)]
    {
        unsafe {
            let root = YGNodeNewWithConfig(config.as_ptr());
            let _guard = TreeGuard(root);
            YGNodeStyleSetWidth(root, 800.0);
            YGNodeStyleSetHeight(root, 600.0);

            let popover = YGNodeNewWithConfig(config.as_ptr());
            YGNodeStyleSetPositionType(popover, YG_POSITION_TYPE_ABSOLUTE);
            YGNodeStyleSetWidth(popover, 320.0);
            YGNodeStyleSetMaxHeight(popover, 440.0);
            YGNodeStyleSetBorder(popover, YG_EDGE_ALL, 1.0);
            YGNodeStyleSetOverflow(popover, YG_OVERFLOW_HIDDEN);

            let scroll_view = YGNodeNewWithConfig(config.as_ptr());
            YGNodeStyleSetFlex(scroll_view, 1.0);
            YGNodeStyleSetMinHeight(scroll_view, 0.0);
            YGNodeStyleSetOverflow(scroll_view, YG_OVERFLOW_SCROLL);

            let content = YGNodeNewWithConfig(config.as_ptr());
            YGNodeStyleSetHeight(content, content_height);

            YGNodeInsertChild(scroll_view, content, 0);
            YGNodeInsertChild(popover, scroll_view, 0);
            YGNodeInsertChild(root, popover, 0);

            layout(root);

            assert_eq!(h(popover), expected_popover);
            assert_eq!(h(scroll_view), expected_scroll);
            assert_eq!(h(content), content_height);
        }
    }
}

#[test]
fn abs_max_height_short_and_tall_static() {
    let config = ConfigGuard::new(YG_ERRATA_ALL, false);

    // Short static (96 + 2 border = 98)
    unsafe {
        let root = YGNodeNewWithConfig(config.as_ptr());
        let _guard = TreeGuard(root);
        YGNodeStyleSetWidth(root, 800.0);
        YGNodeStyleSetHeight(root, 600.0);

        let popover = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetPositionType(popover, YG_POSITION_TYPE_ABSOLUTE);
        YGNodeStyleSetWidth(popover, 320.0);
        YGNodeStyleSetMaxHeight(popover, 440.0);
        YGNodeStyleSetBorder(popover, YG_EDGE_ALL, 1.0);
        YGNodeStyleSetOverflow(popover, YG_OVERFLOW_HIDDEN);

        let popover_view = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetFlex(popover_view, 1.0);
        YGNodeStyleSetMinHeight(popover_view, 0.0);

        let block = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetHeight(block, 96.0);

        YGNodeInsertChild(popover_view, block, 0);
        YGNodeInsertChild(popover, popover_view, 0);
        YGNodeInsertChild(root, popover, 0);

        layout(root);

        assert_eq!(h(popover), 98.0);
        assert_eq!(h(popover_view), 96.0);
        assert_eq!(h(block), 96.0);
    }

    // Tall static (44 + 788 + 68 = 900 -> clamped to 440, footer stays visible inside 438)
    unsafe {
        let root = YGNodeNewWithConfig(config.as_ptr());
        let _guard = TreeGuard(root);
        YGNodeStyleSetWidth(root, 800.0);
        YGNodeStyleSetHeight(root, 600.0);

        let popover = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetPositionType(popover, YG_POSITION_TYPE_ABSOLUTE);
        YGNodeStyleSetWidth(popover, 320.0);
        YGNodeStyleSetMaxHeight(popover, 440.0);
        YGNodeStyleSetBorder(popover, YG_EDGE_ALL, 1.0);
        YGNodeStyleSetOverflow(popover, YG_OVERFLOW_HIDDEN);

        let popover_view = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetFlex(popover_view, 1.0);
        YGNodeStyleSetMinHeight(popover_view, 0.0);

        let header = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetHeight(header, 44.0);

        let body = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetFlex(body, 1.0);
        YGNodeStyleSetMinHeight(body, 0.0);
        YGNodeStyleSetOverflow(body, YG_OVERFLOW_HIDDEN);

        let inner = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetHeight(inner, 788.0);

        let footer = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetHeight(footer, 68.0);

        YGNodeInsertChild(body, inner, 0);
        YGNodeInsertChild(popover_view, header, 0);
        YGNodeInsertChild(popover_view, body, 1);
        YGNodeInsertChild(popover_view, footer, 2);
        YGNodeInsertChild(popover, popover_view, 0);
        YGNodeInsertChild(root, popover, 0);

        layout(root);

        assert_eq!(h(popover), 440.0);
        assert_eq!(h(popover_view), 438.0);
        assert_eq!(h(body), 326.0);
        assert_eq!(top(footer), 370.0);
        assert_eq!(h(footer), 68.0);
    }
}

#[test]
fn abs_max_height_dynamic_short_tall_short_relayout() {
    let config = ConfigGuard::new(YG_ERRATA_ALL, false);
    let tree = build_popover_detail(config.as_ptr(), 120.0);

    // Generation 1: SHORT
    layout(tree.root);
    assert_eq!(h(tree.popover), 234.0);
    assert_eq!(h(tree.popover_view), 232.0);
    assert_eq!(h(tree.scroll_view), 120.0);
    assert_eq!(top(tree.footer), 120.0);

    // Generation 2: TALL
    unsafe {
        YGNodeStyleSetHeight(tree.content, 700.0);
    }
    layout(tree.root);
    assert_eq!(h(tree.popover), 440.0);
    assert_eq!(h(tree.popover_view), 438.0);
    assert_eq!(h(tree.detail), 394.0);
    assert_eq!(h(tree.scroll_view), 326.0);
    assert_eq!(h(tree.content), 700.0);
    assert_eq!(top(tree.footer), 326.0);

    // Generation 3: SHORT again
    unsafe {
        YGNodeStyleSetHeight(tree.content, 120.0);
    }
    layout(tree.root);
    assert_eq!(h(tree.popover), 234.0);
    assert_eq!(h(tree.popover_view), 232.0);
    assert_eq!(h(tree.detail), 188.0);
    assert_eq!(h(tree.scroll_view), 120.0);
    assert_eq!(top(tree.footer), 120.0);
}

#[test]
fn non_absolute_max_height_and_flex_basis_variants() {
    let config = ConfigGuard::new(YG_ERRATA_ALL, false);

    // Non-absolute maxHeight container with flex: 1 + ScrollView + footer:
    // - Under classic errata (FlexBasisAsIntrinsicSize), a non-flexing container
    //   wrapping a flex: 1 child collapses to its border (2.0), whereas a
    //   flexing maxHeight container or strict conformance clamps to 440.0.
    for (errata, flex_card, expected_card, expected_scroll, expected_footer_top) in [
        (YG_ERRATA_ALL, false, 2.0, 0.0, 44.0),
        (YG_ERRATA_ALL, true, 440.0, 326.0, 326.0),
        (
            YG_ERRATA_MIN_SIZE_UNDEFINED_INSTEAD_OF_AUTO,
            false,
            440.0,
            326.0,
            326.0,
        ),
    ] {
        let case_config = ConfigGuard::new(errata, false);
        unsafe {
            let root = YGNodeNewWithConfig(case_config.as_ptr());
            let _guard = TreeGuard(root);
            YGNodeStyleSetWidth(root, 320.0);
            YGNodeStyleSetHeight(root, 600.0);

            let card = YGNodeNewWithConfig(case_config.as_ptr());
            if flex_card {
                YGNodeStyleSetFlex(card, 1.0);
            }
            YGNodeStyleSetMaxHeight(card, 440.0);
            YGNodeStyleSetBorder(card, YG_EDGE_ALL, 1.0);
            YGNodeStyleSetOverflow(card, YG_OVERFLOW_HIDDEN);

            let popover_view = YGNodeNewWithConfig(case_config.as_ptr());
            YGNodeStyleSetFlex(popover_view, 1.0);
            YGNodeStyleSetMinHeight(popover_view, 0.0);

            let header = YGNodeNewWithConfig(case_config.as_ptr());
            YGNodeStyleSetHeight(header, 44.0);

            let detail = YGNodeNewWithConfig(case_config.as_ptr());
            YGNodeStyleSetFlex(detail, 1.0);
            YGNodeStyleSetMinHeight(detail, 0.0);

            let scroll_view = YGNodeNewWithConfig(case_config.as_ptr());
            YGNodeStyleSetFlex(scroll_view, 1.0);
            YGNodeStyleSetMinHeight(scroll_view, 0.0);
            YGNodeStyleSetOverflow(scroll_view, YG_OVERFLOW_SCROLL);

            let content = YGNodeNewWithConfig(case_config.as_ptr());
            YGNodeStyleSetHeight(content, 700.0);

            let footer = YGNodeNewWithConfig(case_config.as_ptr());
            YGNodeStyleSetHeight(footer, 68.0);

            YGNodeInsertChild(scroll_view, content, 0);
            YGNodeInsertChild(detail, scroll_view, 0);
            YGNodeInsertChild(detail, footer, 1);
            YGNodeInsertChild(popover_view, header, 0);
            YGNodeInsertChild(popover_view, detail, 1);
            YGNodeInsertChild(card, popover_view, 0);
            YGNodeInsertChild(root, card, 0);

            layout(root);

            assert_eq!(
                h(card),
                expected_card,
                "errata={errata} flex_card={flex_card}"
            );
            if expected_card == 440.0 {
                assert_eq!(h(scroll_view), expected_scroll);
                assert_eq!(h(content), 700.0);
                assert_eq!(top(footer), expected_footer_top);
            }
        }
    }

    // flexBasis: auto vs numeric flexBasis: 0 inside abs maxHeight: 440
    unsafe {
        let root = YGNodeNewWithConfig(config.as_ptr());
        let _guard = TreeGuard(root);
        YGNodeStyleSetWidth(root, 800.0);
        YGNodeStyleSetHeight(root, 600.0);

        let popover = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetPositionType(popover, YG_POSITION_TYPE_ABSOLUTE);
        YGNodeStyleSetWidth(popover, 320.0);
        YGNodeStyleSetMaxHeight(popover, 440.0);
        YGNodeStyleSetBorder(popover, YG_EDGE_ALL, 1.0);

        let auto_wrap = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetFlexGrow(auto_wrap, 1.0);
        YGNodeStyleSetFlexShrink(auto_wrap, 1.0);
        YGNodeStyleSetFlexBasisAuto(auto_wrap);
        YGNodeStyleSetMinHeight(auto_wrap, 0.0);

        let zero_basis = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetFlexGrow(zero_basis, 1.0);
        YGNodeStyleSetFlexBasis(zero_basis, 0.0);
        YGNodeStyleSetMinHeight(zero_basis, 0.0);

        let scroll_view = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetFlex(scroll_view, 1.0);
        YGNodeStyleSetMinHeight(scroll_view, 0.0);
        YGNodeStyleSetOverflow(scroll_view, YG_OVERFLOW_SCROLL);

        let content = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetHeight(content, 700.0);

        let footer = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetHeight(footer, 68.0);

        YGNodeInsertChild(scroll_view, content, 0);
        YGNodeInsertChild(zero_basis, scroll_view, 0);
        YGNodeInsertChild(zero_basis, footer, 1);
        YGNodeInsertChild(auto_wrap, zero_basis, 0);
        YGNodeInsertChild(popover, auto_wrap, 0);
        YGNodeInsertChild(root, popover, 0);

        layout(root);

        assert_eq!(h(popover), 440.0);
        assert_eq!(h(auto_wrap), 438.0);
        assert_eq!(h(zero_basis), 438.0);
        assert_eq!(h(scroll_view), 370.0);
        assert_eq!(h(content), 700.0);
        assert_eq!(top(footer), 370.0);
    }

    // Percentage flexBasis updates when parent resizes even when child is clean
    unsafe {
        let root = YGNodeNewWithConfig(config.as_ptr());
        let _guard = TreeGuard(root);
        YGNodeStyleSetWidth(root, 320.0);
        YGNodeStyleSetHeight(root, 400.0);

        let child = YGNodeNewWithConfig(config.as_ptr());
        YGNodeStyleSetFlexBasisPercent(child, 50.0);
        YGNodeInsertChild(root, child, 0);

        YGNodeCalculateLayout(root, 320.0, 400.0, YG_DIRECTION_LTR);
        assert_eq!(h(child), 200.0);

        YGNodeStyleSetHeight(root, 200.0);
        YGNodeCalculateLayout(root, 320.0, 200.0, YG_DIRECTION_LTR);
        assert_eq!(h(child), 100.0);
    }
}
