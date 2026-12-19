use crate::css_parser as css;
use bun_alloc::Arena as Bump;
use css::{CssResult as Result, PrintErr, Printer};

use crate::css_properties::align::AlignHandler;
use crate::css_properties::background::BackgroundHandler;
use crate::css_properties::border::BorderHandler;
use crate::css_properties::box_shadow::BoxShadowHandler;
use crate::css_properties::custom::CustomPropertyName;
use crate::css_properties::flex::FlexHandler;
use crate::css_properties::font::FontHandler;
use crate::css_properties::margin_padding::{
    InsetHandler, MarginHandler, PaddingHandler, ScrollMarginHandler,
};
use crate::css_properties::prefix_handler::FallbackHandler;
use crate::css_properties::size::SizeHandler;
use crate::css_properties::text::Direction;
use crate::css_properties::transform::TransformHandler;
use crate::css_properties::transition::TransitionHandler;
use crate::css_properties::ui::ColorSchemeHandler;

pub type DeclarationList<'bump> = bun_alloc::ArenaVec<'bump, css::Property<'bump>>;

/// A CSS declaration block.
///
/// Properties are separated into a list of `!important` declararations,
/// and a list of normal declarations. This reduces memory usage compared
/// with storing a boolean along with each property.
///
/// TODO: multiarraylist will probably be faster here, as it makes one allocation
/// instead of two.
pub struct DeclarationBlock<'bump> {
    /// A list of `!important` declarations in the block.
    pub(crate) important_declarations: DeclarationList<'bump>,
    /// A list of normal declarations in the block.
    pub(crate) declarations: DeclarationList<'bump>,
}

impl<'bump> DeclarationBlock<'bump> {
    pub(crate) fn is_empty(&self) -> bool {
        self.declarations.is_empty() && self.important_declarations.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.declarations.len() + self.important_declarations.len()
    }

    pub(crate) fn append(&mut self, other: &mut Self) {
        self.declarations.append(&mut other.declarations);
        self.important_declarations
            .append(&mut other.important_declarations);
    }

    pub(crate) fn new_in(bump: &'bump Bump) -> Self {
        Self {
            important_declarations: DeclarationList::new_in(bump),
            declarations: DeclarationList::new_in(bump),
        }
    }

    pub(crate) fn minify(
        &mut self,
        handler: &mut DeclarationHandler<'bump>,
        important_handler: &mut DeclarationHandler<'bump>,
        context: &mut css::PropertyHandlerContext<'_, 'bump>,
    ) {
        let bump = context.arena;

        // Two calls over a shared inner fn; iterate via &mut, move prop out
        // and overwrite the slot.
        #[inline]
        fn handle<'bump>(
            decls: &mut DeclarationList<'bump>,
            ctx: &mut css::PropertyHandlerContext<'_, 'bump>,
            hndlr: &mut DeclarationHandler<'bump>,
            important: bool,
        ) {
            for prop in decls.iter_mut() {
                ctx.is_important = important;

                let handled = hndlr.handle_property(prop, ctx);

                if !handled {
                    if prop.is_all() {
                        hndlr.finalize(ctx);
                        if prop.resets_all() {
                            ctx.remove_logical_rules();
                        }
                    }
                    // Move the value out and overwrite the slot with a
                    // non-allocating placeholder so the source list's drop is a
                    // no-op.
                    hndlr
                        .decls
                        .push(core::mem::replace(prop, placeholder_property()));
                }
            }
        }

        if !self.important_declarations.is_empty() {
            important_handler.decls.reserve(self.important_declarations.len());
            handle(
                &mut self.important_declarations,
                context,
                important_handler,
                true,
            );
            context.is_important = true;
            important_handler.finalize(context);
            self.important_declarations =
                core::mem::replace(&mut important_handler.decls, DeclarationList::new_in(bump));
        }

        if !self.declarations.is_empty() {
            handler.decls.reserve(self.declarations.len());
            handle(&mut self.declarations, context, handler, false);
            context.is_important = false;
            handler.finalize(context);
            self.declarations = core::mem::replace(&mut handler.decls, DeclarationList::new_in(bump));
        }

        context.stage_supports_rules(self);
        if !self.declarations.is_empty() {
            handler.fallback.remove_overridden(&mut self.declarations);
        }
        if !self.important_declarations.is_empty() {
            important_handler
                .fallback
                .remove_overridden(&mut self.important_declarations);
        }
    }
}

/// Non-allocating placeholder used by `minify()` to overwrite moved-out slots.
#[inline(always)]
fn placeholder_property<'bump>() -> css::Property<'bump> {
    css::Property::All(crate::css_properties::CSSWideKeyword::RevertLayer)
}

// ─── to_css ───────────────────────────────────────────────────────────────

impl<'bump> DeclarationBlock<'bump> {
    pub fn to_css(&self, dest: &mut Printer) -> core::result::Result<(), PrintErr> {
        let length = self.len();
        let mut i: usize = 0;

        for decl in self.declarations.iter() {
            decl.to_css(dest, false)?;
            if i != length - 1 {
                dest.write_char(b';')?;
                dest.whitespace()?;
            }
            i += 1;
        }
        for decl in self.important_declarations.iter() {
            decl.to_css(dest, true)?;
            if i != length - 1 {
                dest.write_char(b';')?;
                dest.whitespace()?;
            }
            i += 1;
        }

        Ok(())
    }
}

// ─── parse ────────────────────────────────────────────────────────────────

impl<'bump> DeclarationBlock<'bump> {
    pub fn parse(
        input: &mut css::Parser<'_, 'bump>,
        options: &css::ParserOptions,
    ) -> Result<'bump, DeclarationBlock<'bump>> {
        let bump = input.arena();
        let mut important_declarations = DeclarationList::new_in(bump);
        let mut declarations = DeclarationList::new_in(bump);
        let mut decl_parser = PropertyDeclarationParser {
            important_declarations: &mut important_declarations,
            declarations: &mut declarations,
            options,
        };
        let mut parser = css::RuleBodyParser::new(input, &mut decl_parser);

        while let Some(res) = parser.next() {
            if let Err(e) = res {
                if options.error_recovery == css::ErrorRecovery::All {
                    options.warn(&e);
                    continue;
                }
                // `declarations`/`important_declarations` are bumpalo Vec<Property> and
                // drop on this early return; freeing them is implicit via Drop.
                return Err(e);
            }
        }

        Ok(DeclarationBlock {
            important_declarations,
            declarations,
        })
    }
}

// ─── hash / eql / deep_clone ──────────────────────────────────────────────

impl<'bump> DeclarationBlock<'bump> {
    pub fn eql(&self, other: &Self) -> bool {
        if self.declarations.len() != other.declarations.len()
            || self.important_declarations.len() != other.important_declarations.len()
        {
            return false;
        }
        self.declarations
            .iter()
            .zip(other.declarations.iter())
            .all(|(a, b)| a.eql(b))
            && self
                .important_declarations
                .iter()
                .zip(other.important_declarations.iter())
                .all(|(a, b)| a.eql(b))
    }
}

// ─── PropertyDeclarationParser ────────────────────────────────────────────

pub(crate) struct PropertyDeclarationParser<'a, 'bump> {
    pub important_declarations: &'a mut DeclarationList<'bump>,
    pub declarations: &'a mut DeclarationList<'bump>,
    pub options: &'a css::ParserOptions<'a>,
}

impl<'a, 'bump> css::AtRuleParser<'bump> for PropertyDeclarationParser<'a, 'bump> {
    type Prelude = ();
    type AtRule = ();
}

impl<'a, 'bump> css::QualifiedRuleParser<'bump> for PropertyDeclarationParser<'a, 'bump> {
    type Prelude = ();
    type QualifiedRule = ();
}

impl<'a, 'bump> css::DeclarationParser<'bump> for PropertyDeclarationParser<'a, 'bump> {
    type Declaration = ();

    fn parse_value(
        this: &mut Self,
        name: &'bump [u8],
        input: &mut css::Parser<'_, 'bump>,
    ) -> Result<'bump, Self::Declaration> {
        parse_declaration(
            name,
            input,
            this.declarations,
            this.important_declarations,
            this.options,
        )
    }
}

impl<'a, 'bump> css::RuleBodyItemParser<'bump> for PropertyDeclarationParser<'a, 'bump> {
    fn parse_qualified(_this: &Self) -> bool {
        false
    }

    fn parse_declarations(_this: &Self) -> bool {
        true
    }
}

// ─── parse_declaration ────────────────────────────────────────────────────

pub(crate) fn parse_declaration<'bump>(
    name: &'bump [u8],
    input: &mut css::Parser<'_, 'bump>,
    declarations: &mut DeclarationList<'bump>,
    important_declarations: &mut DeclarationList<'bump>,
    options: &css::ParserOptions,
) -> Result<'bump, ()> {
    parse_declaration_impl(
        name,
        input,
        declarations,
        important_declarations,
        options,
        &mut css::NoComposesCtx,
    )
}

/// The classes a `composes` declaration composes into. Empty where it is not allowed.
fn composing_classes_or_reject<'bump>(
    state: css::ComposesState<'bump>,
    source_location: css::SourceLocation,
    options: &css::ParserOptions,
) -> &'bump [bun_ast::Ref] {
    match state {
        css::ComposesState::Allow { classes, .. } => return classes,
        css::ComposesState::DisallowEntirely => options.reject(
            "\"composes\" is not valid here",
            source_location,
            Box::default(),
        ),
        css::ComposesState::DisallowNested(info) => options.reject(
            "\"composes\" is not allowed inside nested selectors",
            info,
            Box::default(),
        ),
        css::ComposesState::DisallowNotSingleClass(info) => options.reject(
            "\"composes\" only works inside single class selectors",
            source_location,
            Box::new([bun_ast::Data {
                text: b"The parent selector is not a single class selector because of the syntax here:"
                    .as_slice()
                    .into(),
                location: Some(options.source.locate(info)),
            }]),
        ),
    }
    &[]
}

pub(crate) fn parse_declaration_impl<'bump, C>(
    name: &'bump [u8],
    input: &mut css::Parser<'_, 'bump>,
    declarations: &mut DeclarationList<'bump>,
    important_declarations: &mut DeclarationList<'bump>,
    options: &css::ParserOptions,
    composes_ctx: &mut C,
) -> Result<'bump, ()>
where
    C: css::ComposesCtx<'bump> + ?Sized,
{
    let property_id = css::PropertyId::from_string(name);
    let mut delimiters = css::Delimiters::BANG;
    // NOT (tag == custom AND payload tag == custom).
    if !matches!(
        property_id,
        css::PropertyId::Custom(CustomPropertyName::Custom(_))
    ) {
        delimiters |= css::Delimiters::CURLY_BRACKET;
    }
    let mut composing_classes: &[bun_ast::Ref] = &[];
    if input.flags.css_modules() && matches!(property_id, css::PropertyId::Composes) {
        composing_classes = composing_classes_or_reject(
            composes_ctx.composes_state(),
            input.current_source_location(),
            options,
        );
        if composing_classes.is_empty() {
            // Dropped unread: its `from "<file>"` must not import the file.
            while input.next().is_ok() {}
            return Ok(());
        }
    }
    let property = input.parse_until_before(delimiters, |input2: &mut css::Parser| {
        css::Property::parse(property_id, input2, options)
    })?;
    let important = input.next_byte().is_some()
        && input
            .try_parse(|i: &mut css::Parser| -> Result<()> {
                i.expect_delim(b'!')?;
                i.expect_ident_matching(b"important")
            })
            .is_ok();
    input.expect_exhausted()?;

    if let css::Property::Composes(composes) = &property {
        for &class in composing_classes {
            composes_ctx.record_composes(class, composes);
        }
    }
    if important {
        important_declarations.push(property);
    } else {
        declarations.push(property);
    }

    Ok(())
}

/// Per-shorthand-group handler state used by `DeclarationBlock::minify`.
pub struct DeclarationHandler<'bump> {
    pub(crate) background: BackgroundHandler<'bump>,
    pub(crate) border: BorderHandler<'bump>,
    pub(crate) flex: FlexHandler,
    pub(crate) align: AlignHandler,
    pub(crate) size: SizeHandler,
    pub(crate) margin: MarginHandler<'bump>,
    pub(crate) padding: PaddingHandler<'bump>,
    pub(crate) scroll_margin: ScrollMarginHandler<'bump>,
    pub(crate) transition: TransitionHandler<'bump>,
    pub(crate) font: FontHandler<'bump>,
    pub(crate) inset: InsetHandler<'bump>,
    pub(crate) transform: TransformHandler,
    pub(crate) box_shadow: BoxShadowHandler,
    pub(crate) color_scheme: ColorSchemeHandler,
    pub fallback: FallbackHandler,
    pub(crate) direction: Option<Direction>,
    pub(crate) decls: DeclarationList<'bump>,
    /// Bitmask of handlers touched since the last `finalize()`, so `finalize()`
    /// skips untouched handlers instead of calling all 15 on every CSS rule.
    dirty_handlers: u16,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum HandlerKind {
    None = 0,
    Background = 1,
    Border = 2,
    Flex = 3,
    Align = 4,
    Size = 5,
    Margin = 6,
    Padding = 7,
    ScrollMargin = 8,
    Transition = 9,
    Font = 10,
    Inset = 11,
    Transform = 12,
    BoxShadow = 13,
    ColorScheme = 14,
    Fallback = 15,
}

/// Maps a logical `PropertyIdTag` directly to the sole handler that owns it,
/// avoiding a 15-handler linear scan on every CSS declaration.
#[inline]
const fn handler_for_tag(tag: crate::properties::PropertyIdTag) -> HandlerKind {
    use crate::properties::PropertyIdTag as T;
    match tag {
        T::BackgroundColor
        | T::BackgroundImage
        | T::BackgroundPosition
        | T::BackgroundPositionX
        | T::BackgroundPositionY
        | T::BackgroundRepeat
        | T::BackgroundSize
        | T::BackgroundAttachment
        | T::BackgroundOrigin
        | T::BackgroundClip
        | T::Background => HandlerKind::Background,

        T::BorderTopColor
        | T::BorderBottomColor
        | T::BorderLeftColor
        | T::BorderRightColor
        | T::BorderBlockStartColor
        | T::BorderBlockEndColor
        | T::BorderInlineStartColor
        | T::BorderInlineEndColor
        | T::BorderTopWidth
        | T::BorderBottomWidth
        | T::BorderLeftWidth
        | T::BorderRightWidth
        | T::BorderBlockStartWidth
        | T::BorderBlockEndWidth
        | T::BorderInlineStartWidth
        | T::BorderInlineEndWidth
        | T::BorderTopStyle
        | T::BorderBottomStyle
        | T::BorderLeftStyle
        | T::BorderRightStyle
        | T::BorderBlockStartStyle
        | T::BorderBlockEndStyle
        | T::BorderInlineStartStyle
        | T::BorderInlineEndStyle
        | T::BorderTop
        | T::BorderBottom
        | T::BorderLeft
        | T::BorderRight
        | T::BorderBlockStart
        | T::BorderBlockEnd
        | T::BorderInlineStart
        | T::BorderInlineEnd
        | T::BorderBlockColor
        | T::BorderBlockWidth
        | T::BorderBlockStyle
        | T::BorderInlineColor
        | T::BorderInlineWidth
        | T::BorderInlineStyle
        | T::BorderBlock
        | T::BorderInline
        | T::BorderWidth
        | T::BorderStyle
        | T::BorderColor
        | T::Border
        | T::BorderTopLeftRadius
        | T::BorderTopRightRadius
        | T::BorderBottomRightRadius
        | T::BorderBottomLeftRadius
        | T::BorderStartStartRadius
        | T::BorderStartEndRadius
        | T::BorderEndEndRadius
        | T::BorderEndStartRadius
        | T::BorderRadius
        | T::BorderImageSource
        | T::BorderImageSlice
        | T::BorderImageWidth
        | T::BorderImageOutset
        | T::BorderImageRepeat
        | T::BorderImage => HandlerKind::Border,

        T::FlexDirection
        | T::BoxOrient
        | T::BoxDirection
        | T::FlexWrap
        | T::BoxLines
        | T::FlexFlow
        | T::FlexGrow
        | T::BoxFlex
        | T::FlexPositive
        | T::FlexShrink
        | T::FlexNegative
        | T::FlexBasis
        | T::FlexPreferredSize
        | T::Flex
        | T::Order
        | T::BoxOrdinalGroup
        | T::FlexOrder => HandlerKind::Flex,

        T::AlignContent
        | T::FlexLinePack
        | T::JustifyContent
        | T::BoxPack
        | T::FlexPack
        | T::PlaceContent
        | T::AlignSelf
        | T::FlexItemAlign
        | T::JustifySelf
        | T::PlaceSelf
        | T::AlignItems
        | T::BoxAlign
        | T::FlexAlign
        | T::JustifyItems
        | T::PlaceItems
        | T::RowGap
        | T::ColumnGap
        | T::Gap => HandlerKind::Align,

        T::Width
        | T::Height
        | T::MinWidth
        | T::MinHeight
        | T::MaxWidth
        | T::MaxHeight
        | T::BlockSize
        | T::InlineSize
        | T::MinBlockSize
        | T::MinInlineSize
        | T::MaxBlockSize
        | T::MaxInlineSize => HandlerKind::Size,

        T::MarginTop
        | T::MarginBottom
        | T::MarginLeft
        | T::MarginRight
        | T::MarginBlockStart
        | T::MarginBlockEnd
        | T::MarginInlineStart
        | T::MarginInlineEnd
        | T::Margin
        | T::MarginBlock
        | T::MarginInline => HandlerKind::Margin,

        T::PaddingTop
        | T::PaddingBottom
        | T::PaddingLeft
        | T::PaddingRight
        | T::PaddingBlockStart
        | T::PaddingBlockEnd
        | T::PaddingInlineStart
        | T::PaddingInlineEnd
        | T::Padding
        | T::PaddingBlock
        | T::PaddingInline => HandlerKind::Padding,

        T::ScrollMarginTop
        | T::ScrollMarginBottom
        | T::ScrollMarginLeft
        | T::ScrollMarginRight
        | T::ScrollMarginBlockStart
        | T::ScrollMarginBlockEnd
        | T::ScrollMarginInlineStart
        | T::ScrollMarginInlineEnd
        | T::ScrollMargin
        | T::ScrollMarginBlock
        | T::ScrollMarginInline => HandlerKind::ScrollMargin,

        T::TransitionProperty
        | T::TransitionDuration
        | T::TransitionDelay
        | T::TransitionTimingFunction
        | T::Transition => HandlerKind::Transition,

        T::FontFamily
        | T::FontSize
        | T::FontStyle
        | T::FontWeight
        | T::FontStretch
        | T::FontVariantCaps
        | T::LineHeight
        | T::Font => HandlerKind::Font,

        T::Top
        | T::Bottom
        | T::Left
        | T::Right
        | T::InsetBlockStart
        | T::InsetBlockEnd
        | T::InsetInlineStart
        | T::InsetInlineEnd
        | T::Inset
        | T::InsetBlock
        | T::InsetInline => HandlerKind::Inset,

        T::Transform | T::Translate | T::Rotate | T::Scale => HandlerKind::Transform,

        T::BoxShadow => HandlerKind::BoxShadow,

        T::ColorScheme => HandlerKind::ColorScheme,

        T::Color | T::TextShadow => HandlerKind::Fallback,

        _ => HandlerKind::None,
    }
}

impl<'bump> DeclarationHandler<'bump> {
    pub(crate) fn finalize(&mut self, context: &mut css::PropertyHandlerContext<'_, 'bump>) {
        if let Some(direction) = self.direction.take() {
            self.decls.push(css::Property::Direction(direction));
        }

        let dirty = self.dirty_handlers;
        if dirty == 0 {
            return;
        }
        self.dirty_handlers = 0;

        if (dirty & (1 << HandlerKind::Background as u8)) != 0 {
            self.background.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Border as u8)) != 0 {
            self.border.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Flex as u8)) != 0 {
            self.flex.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Align as u8)) != 0 {
            self.align.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Size as u8)) != 0 {
            self.size.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Margin as u8)) != 0 {
            self.margin.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Padding as u8)) != 0 {
            self.padding.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::ScrollMargin as u8)) != 0 {
            self.scroll_margin.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Transition as u8)) != 0 {
            self.transition.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Font as u8)) != 0 {
            self.font.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Inset as u8)) != 0 {
            self.inset.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Transform as u8)) != 0 {
            self.transform.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::BoxShadow as u8)) != 0 {
            self.box_shadow.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::ColorScheme as u8)) != 0 {
            self.color_scheme.finalize(&mut self.decls, context);
        }
        if (dirty & (1 << HandlerKind::Fallback as u8)) != 0 {
            self.fallback.finalize(&mut self.decls, context);
        }
    }

    pub(crate) fn handle_property(
        &mut self,
        property: &css::Property<'bump>,
        context: &mut css::PropertyHandlerContext<'_, 'bump>,
    ) -> bool {
        let kind = match property {
            css::Property::Custom(_) => {
                // Only `FontHandler` inspects `Property::Custom`, and only while holding a `font` shorthand.
                if (self.dirty_handlers & (1 << HandlerKind::Font as u8)) != 0 {
                    return self.font.handle_property(property, &mut self.decls, context);
                }
                return false;
            }
            css::Property::Unparsed(u) => handler_for_tag(u.property_id.tag()),
            _ => handler_for_tag(property.variant_tag()),
        };

        let handled = match kind {
            HandlerKind::None => return false,
            HandlerKind::Background => self
                .background
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Border => self
                .border
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Flex => self
                .flex
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Align => self
                .align
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Size => self
                .size
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Margin => self
                .margin
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Padding => self
                .padding
                .handle_property(property, &mut self.decls, context),
            HandlerKind::ScrollMargin => self
                .scroll_margin
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Transition => self
                .transition
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Font => self
                .font
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Inset => self
                .inset
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Transform => self
                .transform
                .handle_property(property, &mut self.decls, context),
            HandlerKind::BoxShadow => self
                .box_shadow
                .handle_property(property, &mut self.decls, context),
            HandlerKind::ColorScheme => self
                .color_scheme
                .handle_property(property, &mut self.decls, context),
            HandlerKind::Fallback => self
                .fallback
                .handle_property(property, &mut self.decls, context),
        };
        if handled {
            self.dirty_handlers |= 1u16 << (kind as u8);
        }
        handled
    }

    pub(crate) fn new(bump: &'bump Bump) -> Self {
        Self {
            background: Default::default(),
            border: Default::default(),
            flex: Default::default(),
            align: Default::default(),
            size: Default::default(),
            margin: Default::default(),
            padding: Default::default(),
            scroll_margin: Default::default(),
            transition: Default::default(),
            font: Default::default(),
            inset: Default::default(),
            transform: Default::default(),
            box_shadow: Default::default(),
            color_scheme: Default::default(),
            fallback: Default::default(),
            direction: None,
            decls: DeclarationList::new_in(bump),
            dirty_handlers: 0,
        }
    }
}
