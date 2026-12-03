import SwiftUI

/// The single shared app-icon grid engine used by Classic Stride and the iPhone-style launcher.
/// Screens may tune spacing and column count, but grid construction and layout stay centralized.
struct StrideAppIconGrid<Content: View>: View {
    let columns: Int
    let columnSpacing: CGFloat
    let rowSpacing: CGFloat
    let alignment: HorizontalAlignment
    let horizontalPadding: CGFloat
    private let content: Content

    init(
        columns: Int,
        columnSpacing: CGFloat,
        rowSpacing: CGFloat,
        alignment: HorizontalAlignment = .center,
        horizontalPadding: CGFloat = 0,
        @ViewBuilder content: () -> Content
    ) {
        self.columns = max(1, columns)
        self.columnSpacing = columnSpacing
        self.rowSpacing = rowSpacing
        self.alignment = alignment
        self.horizontalPadding = horizontalPadding
        self.content = content()
    }

    var body: some View {
        LazyVGrid(
            columns: Array(repeating: GridItem(.flexible(), spacing: columnSpacing), count: columns),
            alignment: alignment,
            spacing: rowSpacing
        ) {
            content
        }
        .padding(.horizontal, horizontalPadding)
    }
}
