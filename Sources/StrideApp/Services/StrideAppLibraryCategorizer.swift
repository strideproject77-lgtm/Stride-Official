import Foundation

/// SpringBoard-style App Library groups. Classification is based on imported app
/// metadata available to Stride (resolved label and source filename), never a
/// hard-coded package allow-list.
enum StrideAppLibraryGroup: String, CaseIterable, Identifiable {
    case utilities
    case creativity
    case social
    case entertainment
    case productivityFinance
    case informationReading
    case games
    case other

    var id: String { rawValue }

    var title: String {
        switch self {
        case .utilities: return "Utilities"
        case .creativity: return "Creativity"
        case .social: return "Social"
        case .entertainment: return "Entertainment"
        case .productivityFinance: return "Productivity & Finance"
        case .informationReading: return "Information & Reading"
        case .games: return "Games"
        case .other: return "Other"
        }
    }

    var symbol: String {
        switch self {
        case .utilities: return "wrench.and.screwdriver.fill"
        case .creativity: return "paintpalette.fill"
        case .social: return "person.2.fill"
        case .entertainment: return "play.rectangle.fill"
        case .productivityFinance: return "briefcase.fill"
        case .informationReading: return "book.fill"
        case .games: return "gamecontroller.fill"
        case .other: return "square.grid.2x2.fill"
        }
    }

    fileprivate var keywords: [String: Int] {
        switch self {
        case .utilities:
            return [
                "utility": 5, "utilities": 5, "tool": 4, "tools": 4, "file": 3,
                "files": 3, "manager": 2, "calculator": 5, "clock": 4, "settings": 5,
                "setting": 5, "vpn": 5, "browser": 3, "keyboard": 4, "launcher": 3,
                "cleaner": 3, "scanner": 3, "wifi": 4, "remote": 2, "device": 2,
                "system": 2, "backup": 3, "share": 2, "transfer": 3, "weather": 4
            ]
        case .creativity:
            return [
                "camera": 5, "photo": 5, "photos": 5, "gallery": 4, "draw": 5,
                "drawing": 5, "editor": 3, "editing": 3, "design": 5, "paint": 5,
                "art": 4, "pixel": 2, "collage": 4, "videoeditor": 4, "filter": 2,
                "studio": 2, "musicmaker": 4, "recorder": 2
            ]
        case .social:
            return [
                "social": 5, "chat": 5, "message": 4, "messenger": 5, "telegram": 6,
                "discord": 6, "whatsapp": 6, "instagram": 6, "facebook": 6, "threads": 5,
                "snapchat": 6, "reddit": 5, "tiktok": 5, "signal": 5, "wechat": 5,
                "twitter": 5, "x": 1, "community": 3, "dating": 3, "meet": 2
            ]
        case .entertainment:
            return [
                "video": 4, "music": 5, "player": 3, "stream": 4, "streaming": 4,
                "movie": 5, "movies": 5, "tv": 3, "podcast": 5, "radio": 4,
                "netflix": 6, "youtube": 6, "spotify": 6, "twitch": 5, "primevideo": 6,
                "disney": 5, "sound": 2, "audio": 3, "cinema": 4, "show": 2
            ]
        case .productivityFinance:
            return [
                "office": 5, "document": 4, "documents": 4, "sheet": 3, "spreadsheet": 4,
                "notes": 4, "note": 3, "task": 3, "todo": 4, "calendar": 4, "mail": 3,
                "email": 4, "finance": 5, "bank": 5, "wallet": 5, "pay": 4, "payment": 4,
                "money": 4, "budget": 4, "invoice": 4, "business": 3, "work": 2,
                "drive": 2, "dropbox": 5, "notion": 5, "excel": 5, "word": 3
            ]
        case .informationReading:
            return [
                "book": 5, "books": 5, "reader": 5, "reading": 4, "news": 5,
                "wiki": 5, "wikipedia": 6, "dictionary": 5, "translate": 4,
                "language": 3, "learn": 3, "learning": 3, "education": 4, "course": 3,
                "school": 3, "study": 3, "encyclopedia": 5, "magazine": 4, "article": 3
            ]
        case .games:
            return [
                "game": 5, "games": 5, "gaming": 5, "racing": 5, "racer": 4,
                "runner": 4, "run": 2, "surfer": 5, "subway": 4, "temple": 3,
                "climb": 4, "hill": 3, "2048": 6, "minecraft": 6, "roblox": 6,
                "clash": 5, "blox": 5, "fruit": 2, "pubg": 6, "fortnite": 6,
                "freefire": 6, "football": 4, "soccer": 4, "chess": 4, "puzzle": 4,
                "kart": 4, "driving": 4, "car": 2, "bike": 3, "simulator": 3,
                "adventure": 3, "arcade": 5, "casino": 3, "pool": 3, "board": 2
            ]
        case .other:
            return [:]
        }
    }
}

/// Scores each app against broad app-purpose vocabulary. Exact token matches
/// prevent accidental matches such as "art" inside "party"; compact-name matches
/// support publisher labels like "SubwaySurfers" and "HillClimbRacing".
enum StrideAppLibraryCategorizer {
    static func group(for displayName: String, sourceName: String = "") -> StrideAppLibraryGroup {
        let normalized = normalize(displayName + " " + sourceName)
        let tokens = Set(normalized.split(separator: " ").map(String.init))
        guard !tokens.isEmpty else { return .other }

        var winner: StrideAppLibraryGroup = .other
        var winningScore = 0

        for group in StrideAppLibraryGroup.allCases where group != .other {
            var score = 0
            for (keyword, weight) in group.keywords {
                if tokens.contains(keyword) {
                    score += weight
                } else if normalized.replacingOccurrences(of: " ", with: "").contains(keyword), keyword.count >= 4 {
                    score += max(1, weight - 2)
                }
            }
            if score > winningScore {
                winningScore = score
                winner = group
            }
        }
        return winningScore > 0 ? winner : .other
    }

    private static func normalize(_ value: String) -> String {
        let decomposed = value.folding(options: [.diacriticInsensitive, .caseInsensitive], locale: .current)
        let allowed = decomposed.unicodeScalars.map { scalar -> Character in
            CharacterSet.alphanumerics.contains(scalar) ? Character(scalar) : " "
        }
        return String(allowed)
            .split(whereSeparator: \.isWhitespace)
            .joined(separator: " ")
    }
}
