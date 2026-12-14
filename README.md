# Fehu desk program

The on-chain program behind [fehurune.fun](https://fehurune.fun), a credit desk for Runes on Solana.

- Program address: `FehujV8smPJ8XQ8wuWvzhgibsnRyJtXyHGqbowLs1Efk` (Solana mainnet)
- Framework: Anchor 0.31.1
- Contact for security reports: https://x.com/FehuEtchy

## What the program does

- Cash against Runes: lock Runes, receive USDC from the protocol treasury less a one-time commission, repay exactly the loan amount.
- Buy now, pay later: the LP pool pays for a Rune purchase, the buyer pays it off in weekly installments with a fixed markup.
- LP pool: USDC deposits fund pay-later purchases and earn most of each markup.
- Liquidation: only enough Runes are sold to cover what is owed, and the rest returns to the owner in the same transaction.

Nothing in the program grows with time. Fees and markups are fixed when a position opens.

## Verify the deployed program

The deployed binary is built with [solana-verify](https://github.com/solana-foundation/solana-verifiable-build) from this repository:

```
solana-verify build --library-name fehu_desk --arch v3
solana-verify get-executable-hash target/deploy/fehu_desk.so
solana-verify get-program-hash -u https://api.mainnet-beta.solana.com FehujV8smPJ8XQ8wuWvzhgibsnRyJtXyHGqbowLs1Efk
```

The two hashes are equal for the commit the program was deployed from. The verification status is public at
https://verify.osec.io/status/FehujV8smPJ8XQ8wuWvzhgibsnRyJtXyHGqbowLs1Efk
