import Foundation

enum AndroidAppLabelResolver {
    static func resolve(manifestData: Data, resourceTableData: Data?) -> String? {
        if let value = BinaryManifest.label(in: manifestData) {
            let clean = value.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty, !clean.hasPrefix("@") { return clean }
        }
        guard let resourceTableData,
              let resourceID = BinaryManifest.labelResourceID(in: manifestData) else { return nil }
        return ResourceTable(data: resourceTableData)?.resolveString(resourceID)
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .flatMap { $0.isEmpty ? nil : $0 }
    }

    private enum BinaryManifest {
        static func label(in data: Data) -> String? {
            guard let parsed = parseLabel(in: data) else { return nil }
            switch parsed {
            case .string(let value): return value
            case .resource: return nil
            }
        }

        static func labelResourceID(in data: Data) -> UInt32? {
            guard let parsed = parseLabel(in: data), case .resource(let id) = parsed else { return nil }
            return id
        }

        private enum Value {
            case string(String)
            case resource(UInt32)
        }

        private static func parseLabel(in data: Data) -> Value? {
            if let text = String(data: data, encoding: .utf8),
               text.trimmingCharacters(in: .whitespacesAndNewlines).hasPrefix("<") {
                let delegate = TextManifestDelegate()
                let parser = XMLParser(data: data)
                parser.delegate = delegate
                guard parser.parse(), let label = delegate.label else { return nil }
                return .string(label)
            }

            guard AndroidAppLabelResolver.u16(data, 0) == 0x0003,
                  let rootHeaderSize = AndroidAppLabelResolver.u16(data, 2),
                  let rootSizeRaw = AndroidAppLabelResolver.u32(data, 4),
                  rootHeaderSize >= 8, rootSizeRaw <= UInt32(data.count) else { return nil }
            var cursor = Int(rootHeaderSize)
            let documentEnd = Int(rootSizeRaw)
            var strings: [String] = []
            while cursor + 8 <= documentEnd {
                guard let type = AndroidAppLabelResolver.u16(data, cursor), let size = AndroidAppLabelResolver.u32(data, cursor + 4),
                      size >= 8, Int(size) <= documentEnd - cursor else { return nil }
                let chunkSize = Int(size)
                if type == 0x0001 {
                    guard let pool = StringPool(data: data, offset: cursor) else { return nil }
                    strings = pool.strings
                } else if type == 0x0102, !strings.isEmpty,
                          cursor + 30 <= data.count,
                          let nameIndex = AndroidAppLabelResolver.u32(data, cursor + 20),
                          Int(nameIndex) < strings.count,
                          strings[Int(nameIndex)] == "application",
                          let attributeStart = AndroidAppLabelResolver.u16(data, cursor + 24),
                          let attributeSize = AndroidAppLabelResolver.u16(data, cursor + 26),
                          let attributeCount = AndroidAppLabelResolver.u16(data, cursor + 28),
                          attributeSize >= 20 {
                    let firstAttribute = cursor + 16 + Int(attributeStart)
                    for index in 0..<Int(attributeCount) {
                        let position = firstAttribute + index * Int(attributeSize)
                        guard position + 20 <= cursor + chunkSize,
                              let attributeNameIndex = AndroidAppLabelResolver.u32(data, position + 4),
                              Int(attributeNameIndex) < strings.count else { continue }
                        guard strings[Int(attributeNameIndex)] == "label" else { continue }
                        let rawIndex = AndroidAppLabelResolver.u32(data, position + 8) ?? 0xFFFF_FFFF
                        let valueType = data[position + 15]
                        let valueData = AndroidAppLabelResolver.u32(data, position + 16) ?? 0
                        if valueType == 0x01 { return .resource(valueData) }
                        if valueType == 0x03, Int(valueData) < strings.count {
                            return .string(strings[Int(valueData)])
                        }
                        if rawIndex != 0xFFFF_FFFF, Int(rawIndex) < strings.count {
                            return .string(strings[Int(rawIndex)])
                        }
                    }
                }
                cursor += chunkSize
            }
            return nil
        }
    }

    private final class TextManifestDelegate: NSObject, XMLParserDelegate {
        var label: String?
        func parser(_ parser: XMLParser, didStartElement elementName: String,
                    namespaceURI: String?, qualifiedName qName: String?,
                    attributes attributeDict: [String: String] = [:]) {
            guard elementName == "application" else { return }
            label = attributeDict["android:label"] ?? attributeDict["label"]
        }
    }

    private struct StringPool {
        let strings: [String]
        let chunkSize: Int

        init?(data: Data, offset: Int) {
            guard let headerSize = AndroidAppLabelResolver.u16(data, offset + 2),
                  let rawSize = AndroidAppLabelResolver.u32(data, offset + 4),
                  let stringCount = AndroidAppLabelResolver.u32(data, offset + 8),
                  let flags = AndroidAppLabelResolver.u32(data, offset + 16),
                  let stringsStart = AndroidAppLabelResolver.u32(data, offset + 20),
                  rawSize >= UInt32(headerSize),
                  Int(rawSize) <= data.count - offset,
                  stringCount <= 200_000 else { return nil }
            let size = Int(rawSize)
            let offsetsStart = offset + Int(headerSize)
            guard offsetsStart + Int(stringCount) * 4 <= offset + size,
                  Int(stringsStart) < size else { return nil }
            var values: [String] = []
            values.reserveCapacity(Int(stringCount))
            for index in 0..<Int(stringCount) {
                guard let relative = AndroidAppLabelResolver.u32(data, offsetsStart + index * 4) else { return nil }
                let start = offset + Int(stringsStart) + Int(relative)
                guard start >= offset, start < offset + size else { return nil }
                if flags & 0x100 != 0 {
                    guard let (_, afterCharacters) = AndroidAppLabelResolver.length8(data, start),
                          let (byteLength, bytesStart) = AndroidAppLabelResolver.length8(data, afterCharacters),
                          byteLength <= UInt32(offset + size - bytesStart),
                          let value = String(data: data.subdata(in: bytesStart..<(bytesStart + Int(byteLength))), encoding: .utf8) else { return nil }
                    values.append(value)
                } else {
                    guard let (unitLength, unitsStart) = AndroidAppLabelResolver.length16(data, start),
                          unitLength <= UInt32((offset + size - unitsStart) / 2) else { return nil }
                    var units: [UInt16] = []
                    units.reserveCapacity(Int(unitLength))
                    for unit in 0..<Int(unitLength) {
                        guard let value = AndroidAppLabelResolver.u16(data, unitsStart + unit * 2) else { return nil }
                        units.append(value)
                    }
                    values.append(String(decoding: units, as: UTF16.self))
                }
            }
            self.strings = values
            self.chunkSize = size
        }
    }

    private struct ResourceTable {
        struct TypeChunk {
            let typeID: Int
            let flags: UInt8
            let entryCount: Int
            let entriesStart: Int
            let headerSize: Int
            let offset: Int
            let size: Int
        }
        struct Package {
            let id: Int
            let typeIDOffset: Int
            let chunks: [TypeChunk]
        }

        let data: Data
        let globalStrings: [String]
        let packages: [Package]

        init?(data: Data) {
            guard AndroidAppLabelResolver.u16(data, 0) == 0x0002,
                  let tableHeader = AndroidAppLabelResolver.u16(data, 2),
                  let tableSizeRaw = AndroidAppLabelResolver.u32(data, 4),
                  Int(tableSizeRaw) <= data.count else { return nil }
            let tableEnd = Int(tableSizeRaw)
            var cursor = Int(tableHeader)
            guard let globalPool = StringPool(data: data, offset: cursor) else { return nil }
            let global = globalPool.strings
            cursor += globalPool.chunkSize
            var parsedPackages: [Package] = []
            while cursor + 8 <= tableEnd {
                guard let type = AndroidAppLabelResolver.u16(data, cursor), let sizeRaw = AndroidAppLabelResolver.u32(data, cursor + 4),
                      sizeRaw >= 8, Int(sizeRaw) <= tableEnd - cursor else { return nil }
                let size = Int(sizeRaw)
                if type == 0x0200,
                   let packageID = AndroidAppLabelResolver.u32(data, cursor + 8),
                   let packageHeader = AndroidAppLabelResolver.u16(data, cursor + 2) {
                    let header = Int(packageHeader)
                    let typeOffset = header >= 288 ? Int(AndroidAppLabelResolver.u32(data, cursor + 284) ?? 0) : 0
                    var inner = cursor + header
                    let end = cursor + size
                    var typeChunks: [TypeChunk] = []
                    while inner + 8 <= end {
                        guard let innerType = AndroidAppLabelResolver.u16(data, inner),
                              let innerSizeRaw = AndroidAppLabelResolver.u32(data, inner + 4),
                              innerSizeRaw >= 8, Int(innerSizeRaw) <= end - inner else { break }
                        let innerSize = Int(innerSizeRaw)
                        if innerType == 0x0201,
                           let chunkHeader = AndroidAppLabelResolver.u16(data, inner + 2),
                           let entryCount = AndroidAppLabelResolver.u32(data, inner + 12),
                           let entriesStart = AndroidAppLabelResolver.u32(data, inner + 16) {
                            typeChunks.append(TypeChunk(
                                typeID: Int(data[inner + 8]),
                                flags: data[inner + 9],
                                entryCount: Int(entryCount),
                                entriesStart: Int(entriesStart),
                                headerSize: Int(chunkHeader),
                                offset: inner,
                                size: innerSize
                            ))
                        }
                        inner += innerSize
                    }
                    parsedPackages.append(Package(id: Int(packageID), typeIDOffset: typeOffset, chunks: typeChunks))
                }
                cursor += size
            }
            self.data = data
            self.globalStrings = global
            self.packages = parsedPackages
        }

        func resolveString(_ resourceID: UInt32, depth: Int = 0, visited: Set<UInt32> = []) -> String? {
            guard depth < 5, !visited.contains(resourceID) else { return nil }
            var nextVisited = visited
            nextVisited.insert(resourceID)
            let packageID = Int((resourceID >> 24) & 0xFF)
            let typeID = Int((resourceID >> 16) & 0xFF)
            let entryID = Int(resourceID & 0xFFFF)
            for package in packages where package.id == packageID {
                for chunk in package.chunks where chunk.typeID + package.typeIDOffset == typeID {
                    guard chunk.flags & 0x03 == 0, entryID < chunk.entryCount else { continue }
                    let offsetPosition = chunk.offset + chunk.headerSize + entryID * 4
                    guard offsetPosition + 4 <= chunk.offset + chunk.size,
                          let entryOffset = AndroidAppLabelResolver.u32(data, offsetPosition),
                          entryOffset != 0xFFFF_FFFF else { continue }
                    let entryPosition = chunk.offset + chunk.entriesStart + Int(entryOffset)
                    guard entryPosition + 8 <= chunk.offset + chunk.size,
                          let entrySize = AndroidAppLabelResolver.u16(data, entryPosition),
                          AndroidAppLabelResolver.u16(data, entryPosition + 2).map({ $0 & 0x01 == 0 }) == true else { continue }
                    let valuePosition = entryPosition + Int(entrySize)
                    guard valuePosition + 8 <= chunk.offset + chunk.size else { continue }
                    let valueType = data[valuePosition + 3]
                    guard let value = AndroidAppLabelResolver.u32(data, valuePosition + 4) else { continue }
                    if valueType == 0x03, Int(value) < globalStrings.count {
                        return globalStrings[Int(value)]
                    }
                    if valueType == 0x01 {
                        return resolveString(value, depth: depth + 1, visited: nextVisited)
                    }
                }
            }
            return nil
        }
    }

    private static func u16(_ data: Data, _ offset: Int) -> UInt16? {
        guard offset >= 0, offset + 2 <= data.count else { return nil }
        return UInt16(data[offset]) | (UInt16(data[offset + 1]) << 8)
    }
    private static func u32(_ data: Data, _ offset: Int) -> UInt32? {
        guard offset >= 0, offset + 4 <= data.count else { return nil }
        return UInt32(data[offset]) | (UInt32(data[offset + 1]) << 8)
            | (UInt32(data[offset + 2]) << 16) | (UInt32(data[offset + 3]) << 24)
    }
    private static func length8(_ data: Data, _ offset: Int) -> (UInt32, Int)? {
        guard offset < data.count else { return nil }
        let first = UInt32(data[offset])
        if first & 0x80 == 0 { return (first, offset + 1) }
        guard offset + 1 < data.count else { return nil }
        return (((first & 0x7F) << 8) | UInt32(data[offset + 1]), offset + 2)
    }
    private static func length16(_ data: Data, _ offset: Int) -> (UInt32, Int)? {
        guard let first = AndroidAppLabelResolver.u16(data, offset) else { return nil }
        if first & 0x8000 == 0 { return (UInt32(first), offset + 2) }
        guard let second = AndroidAppLabelResolver.u16(data, offset + 2) else { return nil }
        return ((UInt32(first & 0x7FFF) << 16) | UInt32(second), offset + 4)
    }
}
