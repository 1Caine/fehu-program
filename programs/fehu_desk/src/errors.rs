use anchor_lang::prelude::*;

#[error_code]
pub enum DeskError {
    #[msg("The desk is paused")]
    Paused,
    #[msg("Only the admin can do this")]
    NotAdmin,
    #[msg("A parameter is outside its allowed range")]
    BadParams,
    #[msg("This Rune is not accepted")]
    CollateralDisabled,
    #[msg("Mint does not match")]
    WrongMint,
    #[msg("The price is too old or from the future")]
    StalePrice,
    #[msg("No price")]
    NoPrice,
    #[msg("Below the minimum")]
    BelowMinimum,
    #[msg("Above the maximum for this collateral")]
    AboveMaximum,
    #[msg("The desk has reached its limit for this Rune")]
    ExposureLimit,
    #[msg("Not enough USDC available")]
    InsufficientLiquidity,
    #[msg("Plans run 4, 8 or 12 weeks")]
    BadWeeks,
    #[msg("Position is not in the right state")]
    BadStatus,
    #[msg("Not the owner of this position")]
    NotOwner,
    #[msg("Amount is more than what is owed")]
    Overpay,
    #[msg("The position is healthy and on schedule")]
    NotLiquidatable,
    #[msg("The matching instruction is missing from this transaction")]
    MissingPair,
    #[msg("Fewer Runes were locked than quoted")]
    LockShort,
    #[msg("The sale returned less than the allowed minimum")]
    SaleShort,
    #[msg("Not all Runes taken for the sale were sold")]
    SaleIncomplete,
    #[msg("Only the keeper can liquidate")]
    NotKeeper,
    #[msg("Only the buyback wallet can take revenue")]
    NotBuyback,
    #[msg("The $FEHU mint is already set")]
    AlreadySet,
    #[msg("The price moved too far from the last accepted price")]
    PriceMovedFast,
    #[msg("The price is too far from the pool price")]
    PriceOffPool,
    #[msg("The pool accounts for this Rune are missing or wrong")]
    NoPool,
    #[msg("The liquidity limit for this Rune has not been refreshed")]
    CapStale,
    #[msg("Only a service wallet can do this")]
    NotService,
    #[msg("Arithmetic overflow")]
    MathOverflow,
    #[msg("This is more than the wallet's share of the treasury allows")]
    WalletLimit,
    #[msg("This wallet has too many loans open")]
    TooManyLoans,
    #[msg("The wallet's open loans were not all passed in")]
    LoansMissing,
    #[msg("The limit steps are not valid")]
    BadTiers,
}
