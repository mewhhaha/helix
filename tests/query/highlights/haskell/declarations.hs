identity :: a -> a
-- ^ @function
identity x = x
-- ^ @function

first, second :: Int -> Int
-- ^ @function
--     ^ @function
first x = x
-- ^ @function
second x = x
-- ^ @function

action :: IO ()
-- ^ @function
action = print "ok"
-- ^ @function

callback = \x -> x
-- ^ @function

answer :: Int
-- ^ @variable
answer = 42
-- ^ @variable

addOne :: Int -> Int
-- ^ @function
addOne = (+ 1)
-- ^ @function

increment :: (Int -> Int)
-- ^ @function
increment = (+ 1)
-- ^ @function

wrappedAction :: (Prelude.IO ())
-- ^ @function
wrappedAction = pure ()
-- ^ @function

wrappedValues :: (Maybe (Int -> Int))
-- ^ @variable
wrappedValues = Nothing
-- ^ @variable

nestedIncrement :: (((Int -> Int)))
-- ^ @function
nestedIncrement = (+ 1)
-- ^ @function

nestedAction :: ((Prelude.IO ()))
-- ^ @function
nestedAction = pure ()
-- ^ @function

nestedValues :: ((Maybe (Int -> Int)))
-- ^ @variable
nestedValues = Nothing
-- ^ @variable
