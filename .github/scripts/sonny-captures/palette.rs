/// Give Sonny the synthetic terminal's actual OSC replies before laying out a frame.
pub fn dark() {
    crate::term::heard("\x1b]11;rgb:14/19/1f\x07");
    crate::term::heard("\x1b]10;rgb:e5/e9/ed\x07");
    crate::term::heard("\x1b]4;1;rgb:ec/79/71\x07");
    crate::term::heard("\x1b]4;2;rgb:88/c4/96\x07");
    let theme = crate::term::theme();
    assert!(!crate::term::light());
    assert_eq!(theme.background, Some((0x14, 0x19, 0x1f)));
    assert_eq!(theme.foreground, Some((0xe5, 0xe9, 0xed)));
    assert_eq!(theme.red, Some((0xec, 0x79, 0x71)));
    assert_eq!(theme.green, Some((0x88, 0xc4, 0x96)));
}
