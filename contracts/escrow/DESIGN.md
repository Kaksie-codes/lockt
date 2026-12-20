# Lockt escrow contract: design

One contract holds many safe-pay links. Each link is one item, one price, one seller and (once paid) one buyer.

## States

```
              pay                mark_shipped
   Open ───────────────▶ Paid ───────────────▶ Shipped ──── confirm / timeout ───▶ Released
    │                     │  │                    │
    │ cancel              │  │ confirm            │ dispute (inside window)
    ▼                     │  └──────────▶ Released▼
 Cancelled                │                    Disputed ── resolve(pay seller) ──▶ Released
                          │ cancel /                │
                          │ refund_unshipped        └──── resolve(refund) ───────▶ Refunded
                          ▼
                       Refunded
```

`Released`, `Refunded` and `Cancelled` are final. Nothing moves a link out of them.

## Who can do what, and when

| Function | Who signs | Allowed from | Time rule | Result |
|---|---|---|---|---|
| `create_link` | seller | — | windows within bounds | `Open` |
| `pay` | buyer | `Open` | — | `Paid`, money moves into the contract |
| `mark_shipped` | seller | `Paid` | at or before `paid_at + ship_window` | `Shipped`, confirm window starts |
| `confirm` | buyer | `Paid`, `Shipped` | — | `Released` to the seller |
| `dispute` | buyer | `Shipped` | before `shipped_at + confirm_window` | `Disputed` |
| `release_after_timeout` | anyone | `Shipped` | at or after `shipped_at + confirm_window` | `Released` to the seller |
| `refund_unshipped` | anyone | `Paid` | after `paid_at + ship_window` | `Refunded` to the buyer |
| `cancel` | seller | `Open` / `Paid` | — | `Cancelled` / `Refunded` to the buyer |
| `resolve` | arbiter | `Disputed` | — | `Released` or `Refunded` |
| `set_asset`, `set_config`, `set_admin` | admin | — | — | config only, never moves money |

The two time windows meet exactly: at the deadline second the seller can still ship (refund opens one second later), and the buyer's dispute closes at the same second that release opens. There's no gap where nobody can act and no overlap where both can.

## Where the money can go

- **Release:** `amount − fee` to the seller and `fee` to the platform. The fee is `amount × fee_bps / 10,000`.
- **Refund:** the full `amount` to the buyer. No fee is ever taken on a refund.
- Nobody, including the admin and the arbiter, can send a link's money anywhere else.

## Loopholes we close

| Attack or failure | What stops it |
|---|---|
| A buyer goes silent to hold the seller's money forever | Anyone can call `release_after_timeout` once the window ends |
| A seller takes payment and never ships | Anyone can call `refund_unshipped` after the ship-by deadline; the money can only go to the buyer |
| A buyer disputes after using the item for weeks | `dispute` only works inside the confirm window |
| The platform raises its fee on a live sale | The fee is copied into the link when it's created (`fee_bps`); later changes affect new links only |
| The admin sets a huge fee | Capped at 5% (`MAX_FEE_BPS`) in the constructor and in `set_config` |
| A fake token is used to trick buyers | Only assets the admin allows can be used for new links |
| Blocking an asset traps money already locked in it | Blocking only affects new links; existing ones settle normally |
| A seller buys their own link to fake sales history | `pay` rejects the seller |
| The arbiter judges a deal they're part of | The arbiter can't create or pay links |
| The seller swaps the item after payment | `item_ref` is a hash of the listing, fixed at creation; the app checks it |
| Re-entrancy during payouts | State is saved before any token moves |
| A link is settled twice | Final states accept no further actions |

## Trust assumptions (honest)

- **The arbiter is trusted.** In disputes, one address decides. For the hackathon that's the platform. Later options: a panel, evidence rules, or a decentralised court.
- **"Shipped" is the seller's word.** The contract can't see a parcel. The confirm window and the dispute path are the buyer's protection.
- **The admin is trusted to allow real assets** and set a fair fee (within the 5% cap).

## Choices and the alternatives we turned down

- **The seller creates the link, not the buyer.** The price and item are fixed by the seller before the buyer sees them, so a buyer can't change the price, and the link can be shared in any chat.
- **One contract for all links**, not one contract per sale. It's cheaper and simpler to index. The trade-off is that a bug affects every link, which is why the rules are small and fully tested.
- **The arbiter makes a yes or no call** (pay the seller, or refund in full), not a percentage split. Simpler to reason about and to show in the UI. A split can be added later.
- **The confirm minimum is 60 seconds** so judges can watch the timeout path live on testnet. Production should use at least 24 hours.
